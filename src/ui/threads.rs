// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use crate::core::date::humanize_date;
use crate::core::thread::{EmailThread, EmailThreadList, Flag};
use crate::ui::utils;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{HighlightSpacing, List, ListItem, ListState},
};
use regex::{Regex, RegexBuilder};
use std::rc::Rc;

const MAX_SEARCH_LEN: usize = 256;
const REGEX_SIZE_LIMIT: usize = 1 << 16;

/// Truncate `q` to at most `MAX_SEARCH_LEN` bytes without splitting a
/// multi-byte UTF-8 character.
fn truncate_query(q: &str) -> &str {
    if q.len() <= MAX_SEARCH_LEN {
        return q;
    }
    let mut end = MAX_SEARCH_LEN;
    while !q.is_char_boundary(end) {
        end -= 1;
    }
    &q[..end]
}

/// Build a case-insensitive search regex, falling back to a literal match
/// when the query is not a valid (or too large) regex.
fn compile_search(q: &str) -> (String, Regex) {
    let q = truncate_query(q);
    let re = RegexBuilder::new(q)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .unwrap_or_else(|_| {
            RegexBuilder::new(&regex::escape(q))
                .case_insensitive(true)
                .build()
                .expect("escaped literal is always a valid regex")
        });
    (q.to_string(), re)
}

struct Row {
    depth: usize,
    thread: Rc<EmailThread>,
    status: crate::ui::markers::PatchStatus,
    superseded: bool,
    /// Number of replies below this email in the full thread tree.
    descendants: u32,
    /// Whether no later sibling follows this row (draws `└─` vs `├─`).
    last: bool,
    /// Bit `k` is set when the ancestor at depth `k` has a later sibling,
    /// so a `│` guide must be drawn in that column. Depths >= 64 are not
    /// tracked and render as blank.
    guides: u64,
}

/// Compute the `last` and `guides` fields of every row with a single
/// backward pass, so connectors stay correct after filtering.
fn compute_tree_guides(rows: &mut [Row]) {
    // `seen[d]` is true when a later row at depth `d` exists before any
    // shallower row, i.e. the current depth-`d` branch continues below.
    let mut seen: Vec<bool> = Vec::new();
    for row in rows.iter_mut().rev() {
        let d = row.depth;
        if seen.len() <= d {
            seen.resize(d + 1, false);
        }
        row.last = !seen[d];
        row.guides = (1..d.min(64))
            .filter(|&k| seen[k])
            .fold(0, |acc, k| acc | (1 << k));
        seen[d] = true;
        seen.truncate(d + 1);
    }
}

/// Build the tree connector drawn before a reply's subject, e.g. `│ ├─ `.
fn tree_prefix(row: &Row) -> String {
    if row.depth == 0 {
        return String::new();
    }
    let mut s = String::with_capacity(row.depth * 4 + 4);
    for k in 1..row.depth {
        let guide = k < 64 && row.guides & (1 << k) != 0;
        s.push_str(if guide { "│ " } else { "  " });
    }
    s.push_str(if row.last { "└─ " } else { "├─ " });
    s
}

/// Scrollable thread list sharing the same `ThreadList` as the `Maildir`.
/// Any structural change made to the maildir (insert/remove/invalidate) is
/// reflected here after calling `invalidate()`.
pub struct ThreadsView {
    threads: EmailThreadList,
    state: ListState,
    rows: Vec<Row>,
    unread_only: bool,
    flagged_only: bool,
    search: Option<(String, Regex)>,
    sender_search: Option<(String, Regex)>,
    markers: bool,
    markers_cache: Rc<std::cell::RefCell<crate::ui::markers::MarkersCache>>,
}

impl ThreadsView {
    /// Rebuild `rows` from the thread tree, applying the active filters.
    fn rebuild_rows(&mut self) {
        self.flatten();

        if self.unread_only {
            self.rows.retain(|r| r.thread.parent.is_unread());
        }

        if self.flagged_only {
            self.rows
                .retain(|r| r.thread.parent.has_mark(Flag::Flagged));
        }

        if let Some((_, ref re)) = self.search {
            self.rows.retain(|r| re.is_match(&r.thread.parent.subject));
        }

        if let Some((_, ref re)) = self.sender_search {
            self.rows
                .retain(|r| re.is_match(&r.thread.parent.from.to_string()));
        }

        compute_tree_guides(&mut self.rows);
    }

    fn flatten(&mut self) {
        self.rows.clear();
        let mut max_versions = std::collections::HashMap::new();
        compute_max_versions(&self.threads.borrow(), &mut max_versions);
        let mut max_descendants = std::collections::HashMap::new();
        compute_max_descendant_versions(&self.threads.borrow(), &mut max_descendants);
        let mut ctx = FlattenCtx {
            markers: self.markers,
            cache: &mut self.markers_cache.borrow_mut(),
            max_versions: &max_versions,
            max_descendants: &max_descendants,
        };
        ctx.flatten(&self.threads.borrow(), 0, &mut self.rows, None, false);
    }

    /// Build the view from a shared `ThreadList`.
    #[cfg(test)]
    pub fn new(threads: EmailThreadList) -> Self {
        Self::with_markers(
            threads,
            false,
            Rc::new(std::cell::RefCell::new(
                crate::ui::markers::MarkersCache::new(Vec::new()),
            )),
        )
    }

    pub fn with_markers(
        threads: EmailThreadList,
        markers: bool,
        markers_cache: Rc<std::cell::RefCell<crate::ui::markers::MarkersCache>>,
    ) -> Self {
        let mut view = Self {
            threads,
            state: ListState::default(),
            rows: Vec::new(),
            unread_only: false,
            flagged_only: false,
            search: None,
            sender_search: None,
            markers,
            markers_cache,
        };
        view.rebuild_rows();
        if !view.rows.is_empty() {
            view.state.select(Some(0));
        }
        view
    }

    pub fn prev_email(&mut self, n: usize) {
        if self.rows.is_empty() {
            return;
        }

        if let Some(i) = self.state.selected() {
            self.state.select(Some(i.saturating_sub(n)));
        }
    }

    pub fn next_email(&mut self, n: usize) {
        if self.rows.is_empty() {
            return;
        }

        if let Some(i) = self.state.selected() {
            let next = i.saturating_add(n).min(self.rows.len().saturating_sub(1));
            self.state.select(Some(next));
        }
    }

    pub fn first_email(&mut self) {
        if self.rows.is_empty() {
            return;
        }

        self.state.select(Some(0));
    }

    pub fn last_email(&mut self) {
        if self.rows.is_empty() {
            return;
        }

        self.state.select(Some(self.rows.len().saturating_sub(1)));
    }

    /// Message shown when no row is visible, explaining which filter (if
    /// any) hides the emails.
    fn empty_message(&self) -> String {
        if let Some((q, _)) = &self.search {
            format!("No emails match \"{}\"", utils::truncate_string(q, 40))
        } else if let Some((q, _)) = &self.sender_search {
            format!("No emails from \"{}\"", utils::truncate_string(q, 40))
        } else if self.unread_only {
            "No unread emails".to_string()
        } else if self.flagged_only {
            "No flagged emails".to_string()
        } else {
            "No emails".to_string()
        }
    }

    /// Select the row at `row` lines below the top of the last drawn view.
    /// Returns `true` when that row was already selected.
    pub fn click_row(&mut self, row: usize) -> bool {
        let idx = self.state.offset() + row;
        if idx >= self.rows.len() {
            return false;
        }
        let was_selected = self.state.selected() == Some(idx);
        self.state.select(Some(idx));
        was_selected
    }

    /// Return the 1-based selected row and the number of visible rows.
    pub fn position(&self) -> Option<(usize, usize)> {
        self.state.selected().map(|i| (i + 1, self.rows.len()))
    }

    /// Return the currently highlighted thread, if any.
    pub fn selected(&self) -> Option<Rc<EmailThread>> {
        self.state
            .selected()
            .and_then(|i| self.rows.get(i))
            .map(|r| r.thread.clone())
    }

    /// Return the root thread of the currently highlighted email.
    /// Walks backwards from the selection to find the `depth == 0` entry.
    pub fn selected_root(&self) -> Option<Rc<EmailThread>> {
        let idx = self.state.selected()?;
        for i in (0..=idx).rev() {
            if self.rows[i].depth == 0 {
                return Some(self.rows[i].thread.clone());
            }
        }
        None
    }

    /// Re-flatten from the shared `ThreadList`, preserving the selection by
    /// message-id if still present, otherwise clamping to the new length.
    pub fn invalidate(&mut self) {
        let old_idx = self.state.selected().unwrap_or(0);
        let selected_id = self
            .rows
            .get(old_idx)
            .map(|r| r.thread.parent.message_id.clone());

        self.rebuild_rows();

        let new_idx = selected_id
            .and_then(|id| {
                self.rows
                    .iter()
                    .position(|r| r.thread.parent.message_id == id)
            })
            .unwrap_or_else(|| old_idx.min(self.rows.len().saturating_sub(1)));

        if self.rows.is_empty() {
            self.state.select(None);
        } else {
            self.state.select(Some(new_idx));
        }
    }

    /// Return whether the view is currently filtering to unread only.
    pub fn is_unread_only(&self) -> bool {
        self.unread_only
    }

    /// Return whether the view is currently filtering to flagged only.
    pub fn is_flagged_only(&self) -> bool {
        self.flagged_only
    }

    /// Toggle between unread-only and all emails.
    pub fn toggle_unread(&mut self) {
        self.unread_only = !self.unread_only;
        self.invalidate();
        // When toggling the filter, start from the top so the user sees all results.
        if !self.rows.is_empty() {
            self.state.select(Some(0));
        }
        *self.state.offset_mut() = 0;
    }

    /// Toggle between flagged-only and all emails.
    pub fn toggle_flagged_only(&mut self) {
        self.flagged_only = !self.flagged_only;
        self.invalidate();
        // When toggling the filter, start from the top so the user sees all results.
        if !self.rows.is_empty() {
            self.state.select(Some(0));
        }
        *self.state.offset_mut() = 0;
    }

    /// Set or clear the subject search filter and refresh.
    pub fn set_search(&mut self, query: Option<&str>) {
        self.search = query.map(compile_search);
        self.invalidate();
        if query.is_some() {
            if !self.rows.is_empty() {
                self.state.select(Some(0));
            }
            *self.state.offset_mut() = 0;
        } else {
            let idx = self.state.selected().unwrap_or(0);
            *self.state.offset_mut() = idx.saturating_sub(4);
        }
    }

    /// Return the current search query, if any.
    pub fn search(&self) -> Option<&str> {
        self.search.as_ref().map(|(q, _)| q.as_str())
    }

    /// Set or clear the sender search filter and refresh.
    pub fn set_sender_search(&mut self, query: Option<&str>) {
        self.sender_search = query.map(compile_search);
        self.invalidate();
        if query.is_some() {
            if !self.rows.is_empty() {
                self.state.select(Some(0));
            }
            *self.state.offset_mut() = 0;
        } else {
            let idx = self.state.selected().unwrap_or(0);
            *self.state.offset_mut() = idx.saturating_sub(4);
        }
    }

    /// Return the current sender search query, if any.
    pub fn sender_search(&self) -> Option<&str> {
        self.sender_search.as_ref().map(|(q, _)| q.as_str())
    }

    /// Mark every visible email as read.
    pub fn mark_all_read(&self) {
        for row in &self.rows {
            if row.thread.parent.is_unread() {
                row.thread.parent.mark(Flag::Seen);
            }
        }
    }

    /// Toggle merged status for the currently selected root thread.
    pub fn toggle_merged(&mut self) {
        let Some(root) = self.selected_root() else {
            return;
        };

        let mut cache = self.markers_cache.borrow_mut();
        let current_status = cache.get_status(&root.parent);

        let new_status = if current_status == crate::ui::markers::PatchStatus::Merged {
            crate::ui::markers::PatchStatus::Normal
        } else {
            crate::ui::markers::PatchStatus::Merged
        };

        cache.set_status(&root.parent, new_status);
        drop(cache);
        self.invalidate();
    }
}

/// Width of the status flags column: encrypted, flagged, replied, forwarded.
const FLAGS_W: usize = 4;
/// Width of the date column, fits the longest label (`Mar 3 2024`).
const DATE_W: usize = 11;
/// Width of the unread marker column: `● `.
const UNREAD_W: usize = 2;
/// Below this width the date column is hidden.
const DATE_MIN_WIDTH: usize = 70;

/// Column widths of a thread row, adapted to the available width.
#[derive(Debug, PartialEq)]
struct Columns {
    from: usize,
    subject: usize,
    /// `0` when the date column is hidden.
    date: usize,
}

impl Columns {
    fn new(width: usize) -> Self {
        let from = (width / 5).clamp(10, 24);
        let date = if width >= DATE_MIN_WIDTH { DATE_W } else { 0 };
        let date_gap = if date > 0 { 1 } else { 0 };
        let fixed = UNREAD_W + from + 1 + 1 + FLAGS_W + date_gap + date;
        Self {
            from,
            subject: width.saturating_sub(fixed),
            date,
        }
    }
}

fn flag_span(on: bool, symbol: &'static str, color: Color) -> Span<'static> {
    if on {
        Span::styled(symbol, Style::default().fg(color))
    } else {
        Span::raw(" ")
    }
}

/// Build a single `ListItem` for a thread row.
fn build_row_item(row: &Row, cols: &Columns) -> ListItem<'static> {
    let icons = utils::icons();
    let e = &row.thread.parent;
    let unread = e.is_unread();
    let flagged = e.has_mark(Flag::Flagged);

    let mut text_style = Style::default();
    if unread {
        text_style = text_style.add_modifier(Modifier::BOLD);
    } else if flagged {
        text_style = text_style.fg(Color::Red);
    } else if row.superseded || row.status == crate::ui::markers::PatchStatus::Merged {
        text_style = text_style.fg(utils::DIM_FG);
    } else if row.status == crate::ui::markers::PatchStatus::Reviewed {
        text_style = text_style.fg(Color::Yellow);
    }

    // Keep deep connectors from eating the whole subject column.
    let mut prefix = tree_prefix(row);
    let mut prefix_len = prefix.chars().count();
    let max_prefix = cols.subject / 2;
    if prefix_len > max_prefix {
        prefix = prefix.chars().skip(prefix_len - max_prefix).collect();
        prefix_len = max_prefix;
    }

    let count = if row.depth == 0 && row.descendants > 0 {
        format!(" [{}]", row.descendants)
    } else {
        String::new()
    };

    let subject = if e.subject.is_empty() {
        "(no subject)"
    } else {
        e.subject.as_str()
    };
    let count_len = count.chars().count();
    let subject =
        utils::truncate_string(subject, cols.subject.saturating_sub(prefix_len + count_len));
    let pad = cols
        .subject
        .saturating_sub(prefix_len + subject.chars().count() + count_len);

    let mut spans = vec![
        flag_span(unread, icons.unread, Color::Green),
        Span::raw(" "),
        Span::styled(utils::fit_string(e.from.short(), cols.from), text_style),
        Span::raw(" "),
        Span::styled(prefix, Style::default().fg(Color::DarkGray)),
        Span::styled(subject, text_style),
        Span::styled(count, Style::default().fg(Color::DarkGray)),
        Span::raw(" ".repeat(pad + 1)),
        flag_span(e.is_encrypted, icons.encrypted, Color::Magenta),
        flag_span(flagged, icons.flagged, Color::Yellow),
        flag_span(e.has_mark(Flag::Replied), icons.replied, Color::Yellow),
        flag_span(e.has_mark(Flag::Passed), icons.forwarded, Color::Yellow),
    ];
    if cols.date > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            utils::fit_string(&humanize_date(e.timestamp), cols.date),
            Style::default().fg(Color::Cyan),
        ));
    }
    ListItem::new(Line::from(spans))
}

/// Render the thread list into `area`.
pub fn draw(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, view: &mut ThreadsView) {
    let total = view.rows.len();
    let height = area.height as usize;

    if height == 0 {
        return;
    }
    if total == 0 {
        let msg = ratatui::widgets::Paragraph::new(view.empty_message())
            .alignment(ratatui::layout::Alignment::Center)
            .style(Style::default().fg(Color::DarkGray));
        let row = ratatui::layout::Rect {
            y: area.y + area.height / 2,
            height: 1,
            ..area
        };
        frame.render_widget(msg, row);
        return;
    }

    let selected = view.state.selected().unwrap_or(0);

    // Adjust offset so the selected item is always visible.
    let mut offset = view.state.offset();
    if selected < offset {
        offset = selected;
    } else if selected >= offset + height {
        offset = selected - height + 1;
    }
    *view.state.offset_mut() = offset;

    // One column for the selection bar and one for the scrollbar.
    let cols = Columns::new(area.width.saturating_sub(2) as usize);

    let end = (offset + height).min(total);
    let items: Vec<ListItem> = view.rows[offset..end]
        .iter()
        .map(|row| build_row_item(row, &cols))
        .collect();

    let mut visible_state = ListState::default();
    visible_state.select(Some(selected - offset));

    let list_area = ratatui::layout::Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let widget = List::new(items)
        .highlight_style(Style::default().bg(utils::SELECTION_BG))
        .highlight_symbol(Span::styled("▌", Style::default().fg(Color::Cyan)))
        .highlight_spacing(HighlightSpacing::Always);
    frame.render_stateful_widget(widget, list_area, &mut visible_state);

    utils::render_scrollbar(frame, area, total, height, offset);
}

pub(crate) fn version_of(subject: &str) -> (u32, String) {
    let mut rest = subject.trim();
    let mut version = 1;
    let mut found = false;
    while let Some(inner) = rest.strip_prefix('[') {
        let Some(close) = inner.find(']') else {
            break;
        };
        if !found
            && let Some(v) = inner[..close]
                .split(|c: char| c.is_whitespace() || c == ',')
                .find_map(|t| {
                    let digits = t.strip_prefix('v').or_else(|| t.strip_prefix('V'))?;
                    digits.parse::<u32>().ok()
                })
        {
            version = v;
            found = true;
        }
        rest = inner[close + 1..].trim_start();
    }
    let title = rest.trim();
    let key = if title.is_empty() {
        subject.trim()
    } else {
        title
    };
    (
        version,
        key.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase(),
    )
}

fn is_patch_submission(subject: &str) -> bool {
    let s = subject.trim_start().to_lowercase();
    if s.starts_with("re:") {
        return false;
    }
    if s.starts_with('[')
        && let Some(close) = s.find(']')
    {
        let after = s[close + 1..].trim_start();
        if after.starts_with("re:") {
            return false;
        }
    }
    true
}

fn compute_max_versions(
    threads: &[Rc<EmailThread>],
    max_versions: &mut std::collections::HashMap<String, u32>,
) {
    for thread in threads {
        let (ver, key) = version_of(&thread.parent.subject);
        let entry = max_versions.entry(key).or_insert(0);
        if ver > *entry {
            *entry = ver;
        }
        compute_max_versions(&thread.replies.borrow(), max_versions);
    }
}

fn compute_max_descendant_versions(
    threads: &[Rc<EmailThread>],
    max_descendants: &mut std::collections::HashMap<String, u32>,
) {
    for thread in threads {
        compute_max_descendant_version_recursive(thread, max_descendants);
    }
}

fn compute_max_descendant_version_recursive(
    thread: &Rc<EmailThread>,
    max_descendants: &mut std::collections::HashMap<String, u32>,
) -> u32 {
    let mut max_ver = 0;
    let subject = thread.parent.subject.trim_start();
    if subject.starts_with('[') {
        let (ver, _) = version_of(subject);
        max_ver = ver;
    }

    for reply in thread.replies.borrow().iter() {
        let child_max = compute_max_descendant_version_recursive(reply, max_descendants);
        if child_max > max_ver {
            max_ver = child_max;
        }
    }
    max_descendants.insert(thread.parent.message_id.clone(), max_ver);
    max_ver
}

fn compute_thread_status(
    thread: &Rc<EmailThread>,
    cache: &mut crate::ui::markers::MarkersCache,
) -> crate::ui::markers::PatchStatus {
    let mut current_status = cache.get_status(&thread.parent);

    if current_status == crate::ui::markers::PatchStatus::Merged {
        return crate::ui::markers::PatchStatus::Merged;
    }

    for reply in thread.replies.borrow().iter() {
        let reply_status = compute_thread_status(reply, cache);
        if reply_status == crate::ui::markers::PatchStatus::Merged {
            return crate::ui::markers::PatchStatus::Merged;
        }
        if reply_status == crate::ui::markers::PatchStatus::Reviewed {
            current_status = crate::ui::markers::PatchStatus::Reviewed;
        }
    }
    current_status
}

/// State shared by every level of the thread-flattening recursion.
struct FlattenCtx<'a> {
    markers: bool,
    cache: &'a mut crate::ui::markers::MarkersCache,
    max_versions: &'a std::collections::HashMap<String, u32>,
    max_descendants: &'a std::collections::HashMap<String, u32>,
}

impl FlattenCtx<'_> {
    fn flatten(
        &mut self,
        threads: &[Rc<EmailThread>],
        depth: usize,
        out: &mut Vec<Row>,
        inherited_status: Option<crate::ui::markers::PatchStatus>,
        inherited_superseded: bool,
    ) {
        for thread in threads {
            let is_patch = is_patch_submission(&thread.parent.subject);

            let mut status = if is_patch {
                crate::ui::markers::PatchStatus::Normal
            } else {
                inherited_status.unwrap_or(crate::ui::markers::PatchStatus::Normal)
            };

            if self.markers && (is_patch || inherited_status.is_none()) {
                status = compute_thread_status(thread, self.cache);
            }

            let (ver, key) = version_of(&thread.parent.subject);
            let superseded_by_key = self
                .max_versions
                .get(&key)
                .map(|&m| ver < m)
                .unwrap_or(false);
            let superseded_by_descendant = self
                .max_descendants
                .get(&thread.parent.message_id)
                .map(|&m| ver > 0 && ver < m)
                .unwrap_or(false);

            let inherited_sup = if is_patch {
                false
            } else {
                inherited_superseded
            };
            let superseded = inherited_sup || superseded_by_key || superseded_by_descendant;

            let idx = out.len();
            out.push(Row {
                depth,
                thread: thread.clone(),
                status,
                superseded,
                descendants: 0,
                last: true,
                guides: 0,
            });
            let replies = thread.replies.borrow();
            self.flatten(&replies, depth + 1, out, Some(status), superseded);
            out[idx].descendants = (out.len() - idx - 1) as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::thread::{Email, EmailThread, EmailThreadList};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    fn tlist(threads: Vec<Rc<EmailThread>>) -> EmailThreadList {
        Rc::new(RefCell::new(threads))
    }

    fn make_email(id: &str, from: &str, subject: &str, unread: bool) -> Email {
        let path = if unread {
            PathBuf::from(format!("/mb/new/{}", id))
        } else {
            PathBuf::from(format!("/mb/cur/{}:2,S", id))
        };
        Email::new(id, None, from, subject, Some(1_700_000_000), path)
    }

    fn make_email_with_flags(id: &str, flags: &str) -> Email {
        Email::new(
            id,
            None,
            "sender",
            "Subject",
            Some(1_700_000_000),
            PathBuf::from(format!("/mb/cur/{}:2,{}", id, flags)),
        )
    }

    fn thread(id: &str, from: &str, subject: &str, unread: bool) -> Rc<EmailThread> {
        Rc::new(EmailThread {
            parent: make_email(id, from, subject, unread),
            replies: RefCell::new(Vec::new()),
        })
    }

    fn with_reply(parent: Rc<EmailThread>, child: Rc<EmailThread>) -> Rc<EmailThread> {
        parent.replies.borrow_mut().push(child);
        parent
    }

    fn rendered_lines(view: &mut ThreadsView, w: u16, h: u16) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                draw(frame, ratatui::layout::Rect::new(0, 0, w, h), view);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let area = buf.area();
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect()
            })
            .collect()
    }

    // ── new ──────────────────────────────────────────────────────────────────

    #[test]
    fn new_empty_has_no_selection() {
        let view = ThreadsView::new(tlist(vec![]));
        assert!(view.selected().is_none());
        assert!(view.rows.is_empty());
    }

    #[test]
    fn new_selects_first_thread() {
        let view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Hello", false),
            thread("b", "Bob", "World", false),
        ]));
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn new_counts_all_rows_including_replies() {
        let parent = with_reply(
            thread("p", "Alice", "Parent", false),
            thread("c", "Bob", "Re: Parent", false),
        );
        let view = ThreadsView::new(tlist(vec![parent]));
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn new_flattens_replies_depth_first() {
        // Tree: A → [B → [C], D]
        let c = thread("c", "", "C", false);
        let b = with_reply(thread("b", "", "B", false), c);
        let d = thread("d", "", "D", false);
        let a = {
            let a = thread("a", "", "A", false);
            a.replies.borrow_mut().push(b);
            a.replies.borrow_mut().push(d);
            a
        };
        let view = ThreadsView::new(tlist(vec![a]));
        // Depth-first: A, B, C, D
        assert_eq!(view.rows.len(), 4);
        let ids: Vec<_> = view
            .rows
            .iter()
            .map(|r| r.thread.parent.message_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
    }

    #[test]
    fn new_assigns_correct_depths() {
        let child = thread("c", "", "Re", false);
        let parent = with_reply(thread("p", "", "Root", false), child);
        let view = ThreadsView::new(tlist(vec![parent]));
        assert_eq!(view.rows[0].depth, 0);
        assert_eq!(view.rows[1].depth, 1);
    }

    // ── selected_root ─────────────────────────────────────────────────────

    #[test]
    fn selected_root_returns_root_when_on_root() {
        let child = thread("c", "", "Re", false);
        let parent = with_reply(thread("p", "", "Root", false), child);
        let view = ThreadsView::new(tlist(vec![parent]));
        // selection is on "p" (depth 0)
        assert_eq!(view.selected_root().unwrap().parent.message_id, "p");
    }

    #[test]
    fn selected_root_returns_root_when_on_reply() {
        let child = thread("c", "", "Re", false);
        let parent = with_reply(thread("p", "", "Root", false), child);
        let mut view = ThreadsView::new(tlist(vec![parent]));
        view.next_email(1); // select "c" (depth 1)
        assert_eq!(view.selected().unwrap().parent.message_id, "c");
        assert_eq!(view.selected_root().unwrap().parent.message_id, "p");
    }

    #[test]
    fn selected_root_on_empty_returns_none() {
        let view = ThreadsView::new(tlist(vec![]));
        assert!(view.selected_root().is_none());
    }

    // ── invalidate ───────────────────────────────────────────────────────────

    #[test]
    fn invalidate_rebuilds_rows() {
        let list = tlist(vec![thread("a", "", "A", false)]);
        let mut view = ThreadsView::new(list.clone());
        assert_eq!(view.rows.len(), 1);
        list.borrow_mut().push(thread("b", "", "B", false));
        view.invalidate();
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn invalidate_preserves_selection_by_message_id() {
        let list = tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]);
        let mut view = ThreadsView::new(list.clone());
        view.next_email(1); // select "b"
        assert_eq!(view.selected().unwrap().parent.message_id, "b");

        // Refresh with same threads in a different order
        *list.borrow_mut() = vec![
            thread("c", "", "C", false),
            thread("b", "", "B", false),
            thread("a", "", "A", false),
        ];
        view.invalidate();
        assert_eq!(view.selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn invalidate_selects_same_index_when_thread_removed() {
        let list = tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
            thread("d", "", "D", false),
        ]);
        let mut view = ThreadsView::new(list.clone());
        view.next_email(1);
        view.next_email(1); // select index 2 ("c")

        // Remove "c" — the item now at index 2 is "d"
        *list.borrow_mut() = vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("d", "", "D", false),
        ];
        view.invalidate();
        assert_eq!(view.selected().unwrap().parent.message_id, "d");
    }

    #[test]
    fn invalidate_clamps_index_when_list_shrinks() {
        let list = tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]);
        let mut view = ThreadsView::new(list.clone());
        view.next_email(1);
        view.next_email(1); // select index 2 ("c")

        // Shrink to one item — index 2 doesn't exist, clamp to 0
        *list.borrow_mut() = vec![thread("a", "", "A", false)];
        view.invalidate();
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn invalidate_to_empty_clears_selection() {
        let list = tlist(vec![thread("a", "", "A", false)]);
        let mut view = ThreadsView::new(list.clone());
        list.borrow_mut().clear();
        view.invalidate();
        assert!(view.selected().is_none());
    }

    #[test]
    fn invalidate_from_empty_to_nonempty_selects_first() {
        let list = tlist(vec![]);
        let mut view = ThreadsView::new(list.clone());
        list.borrow_mut().push(thread("a", "", "A", false));
        view.invalidate();
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    // ── prev / next ───────────────────────────────────────────────────────────

    #[test]
    fn prev_at_first_stays() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
        ]));
        view.prev_email(1);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn next_moves_to_second() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
        ]));
        view.next_email(1);
        assert_eq!(view.selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn next_at_last_stays() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "", "A", false)]));
        view.next_email(1);
        view.next_email(1);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn prev_after_next_returns_to_first() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
        ]));
        view.next_email(1);
        view.prev_email(1);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn next_on_empty_does_not_panic() {
        let mut view = ThreadsView::new(tlist(vec![]));
        view.next_email(1);
        assert!(view.selected().is_none());
    }

    #[test]
    fn prev_on_empty_does_not_panic() {
        let mut view = ThreadsView::new(tlist(vec![]));
        view.prev_email(1);
        assert!(view.selected().is_none());
    }

    #[test]
    fn next_skips_multiple_steps() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
            thread("d", "", "D", false),
            thread("e", "", "E", false),
        ]));
        view.next_email(3);
        assert_eq!(view.selected().unwrap().parent.message_id, "d");
    }

    #[test]
    fn prev_skips_multiple_steps() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
            thread("d", "", "D", false),
            thread("e", "", "E", false),
        ]));
        view.next_email(4);
        view.prev_email(3);
        assert_eq!(view.selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn next_clamps_at_last() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]));
        view.next_email(100);
        assert_eq!(view.selected().unwrap().parent.message_id, "c");
    }

    #[test]
    fn prev_clamps_at_first() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]));
        view.next_email(2);
        view.prev_email(100);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    // ── first / last email ─────────────────────────────────────────────────

    #[test]
    fn first_email_selects_first() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]));
        view.next_email(1);
        view.next_email(1); // select "c"
        view.first_email();
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn last_email_selects_last() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "", "A", false),
            thread("b", "", "B", false),
            thread("c", "", "C", false),
        ]));
        view.last_email();
        assert_eq!(view.selected().unwrap().parent.message_id, "c");
    }

    #[test]
    fn first_email_on_empty_does_not_panic() {
        let mut view = ThreadsView::new(tlist(vec![]));
        view.first_email();
        assert!(view.selected().is_none());
    }

    #[test]
    fn last_email_on_empty_does_not_panic() {
        let mut view = ThreadsView::new(tlist(vec![]));
        view.last_email();
        assert!(view.selected().is_none());
    }

    // ── show_unread / show_all / toggle_unread ─────────────────────────────

    #[test]
    fn show_unread_filters_read_emails() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Unread", true),
            thread("c", "Carol", "Also read", false),
        ]));
        view.toggle_unread();
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn show_all_restores_all_emails() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Unread", true),
        ]));
        view.toggle_unread();
        assert_eq!(view.rows.len(), 1);
        view.toggle_unread();
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn toggle_unread_switches_mode() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Unread", true),
        ]));
        view.toggle_unread();
        assert_eq!(view.rows.len(), 1);
        view.toggle_unread();
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn show_unread_resets_to_first_after_toggle() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Unread", true),
            thread("c", "Carol", "Also unread", true),
        ]));
        view.next_email(1);
        view.next_email(1); // select "c"
        view.toggle_unread();
        // toggle always resets to first item so user sees all results
        assert_eq!(view.selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn show_unread_selects_first_when_selected_is_read() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Also read", false),
            thread("c", "Carol", "Unread", true),
        ]));
        // select "a" (read) — after filtering, selects first unread
        view.toggle_unread();
        assert_eq!(view.selected().unwrap().parent.message_id, "c");
    }

    #[test]
    fn show_unread_with_no_unread_clears_selection() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Also read", false),
        ]));
        view.toggle_unread();
        assert!(view.selected().is_none());
        assert!(view.rows.is_empty());
    }

    #[test]
    fn invalidate_respects_unread_filter() {
        let list = tlist(vec![
            thread("a", "Alice", "Read", false),
            thread("b", "Bob", "Unread", true),
        ]);
        let mut view = ThreadsView::new(list.clone());
        view.toggle_unread();
        assert_eq!(view.rows.len(), 1);

        list.borrow_mut()
            .push(thread("c", "Carol", "New unread", true));
        view.invalidate();
        assert_eq!(view.rows.len(), 2);
    }

    // ── search ──────────────────────────────────────────────────────────────

    #[test]
    fn set_search_filters_by_subject() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Rust is great", false),
            thread("b", "Bob", "Python news", false),
            thread("c", "Carol", "Rust update", false),
        ]));
        view.set_search(Some("rust"));
        assert_eq!(view.rows.len(), 2);
        let ids: Vec<_> = view
            .rows
            .iter()
            .map(|r| r.thread.parent.message_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "c"]);
    }

    #[test]
    fn search_is_case_insensitive() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "HELLO World", false),
            thread("b", "Bob", "goodbye", false),
        ]));
        view.set_search(Some("hello"));
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn clear_search_restores_all() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Rust", false),
            thread("b", "Bob", "Python", false),
        ]));
        view.set_search(Some("rust"));
        assert_eq!(view.rows.len(), 1);
        view.set_search(None);
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn search_returns_current_query() {
        let mut view = ThreadsView::new(tlist(vec![]));
        assert!(view.search().is_none());
        view.set_search(Some("test"));
        assert_eq!(view.search(), Some("test"));
        view.set_search(None);
        assert!(view.search().is_none());
    }

    #[test]
    fn truncate_query_respects_char_boundaries() {
        assert_eq!(truncate_query("short"), "short");
        // 'a' + 128 * 'é' (2 bytes each) = 257 bytes; byte 256 is mid-char.
        let q = format!("a{}", "é".repeat(128));
        let t = truncate_query(&q);
        assert!(t.len() <= MAX_SEARCH_LEN);
        assert_eq!(t, format!("a{}", "é".repeat(127)));
        // 4-byte chars: 65 * 4 = 260 bytes, must cut back to 256.
        let q = "🦀".repeat(65);
        assert_eq!(truncate_query(&q), "🦀".repeat(64));
    }

    #[test]
    fn long_multibyte_search_does_not_panic() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Élodie", "Café", false)]));
        let q = format!("a{}", "é".repeat(128));
        view.set_search(Some(&q));
        assert!(view.search().unwrap().len() <= MAX_SEARCH_LEN);
        view.set_sender_search(Some(&q));
        assert!(view.rows.is_empty());
    }

    #[test]
    fn search_combines_with_unread_filter() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Rust news", true),
            thread("b", "Bob", "Rust update", false),
            thread("c", "Carol", "Python news", true),
        ]));
        view.toggle_unread();
        view.set_search(Some("rust"));
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn search_no_match_clears_selection() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello", false)]));
        view.set_search(Some("zzzzz"));
        assert!(view.rows.is_empty());
        assert!(view.selected().is_none());
    }

    #[test]
    fn search_resets_offset_after_scrolling() {
        let emails: Vec<_> = (0..50)
            .map(|i| {
                let id = format!("msg-{i}");
                let from = format!("user-{i}");
                let subject = if i % 3 == 0 {
                    format!("Rust topic {i}")
                } else {
                    format!("Other topic {i}")
                };
                thread(&id, &from, &subject, false)
            })
            .collect();
        let mut view = ThreadsView::new(tlist(emails));

        // Scroll far down the list
        view.next_email(45);
        // Render with a small viewport so offset advances past the top
        rendered_lines(&mut view, 80, 5);
        assert!(view.state.offset() > 0, "offset should have advanced");

        view.set_search(Some("rust"));
        assert_eq!(view.state.selected(), Some(0));
        assert_eq!(view.state.offset(), 0);
        // Verify all Rust matches are actually visible from the top
        let content = rendered_lines(&mut view, 80, 5).join("\n");
        assert!(
            content.contains("Rust topic 0"),
            "first match should be visible after search, got:\n{content}"
        );
    }

    #[test]
    fn search_regex_matches_pattern() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "[PATCH v3 2/7] nvme: add test", false),
            thread("b", "Bob", "[PATCH v2 1/3] nvme: update", false),
            thread("c", "Carol", "[PATCH v3 1/2] irq: fix bug", false),
        ]));
        view.set_search(Some("v3.*nvme"));
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].thread.parent.message_id, "a");
    }

    #[test]
    fn search_regex_alternation() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "nvme: add test", false),
            thread("b", "Bob", "irq: fix bug", false),
            thread("c", "Carol", "sched: update", false),
        ]));
        view.set_search(Some("nvme|irq"));
        assert_eq!(view.rows.len(), 2);
        let ids: Vec<_> = view
            .rows
            .iter()
            .map(|r| r.thread.parent.message_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn search_invalid_regex_falls_back_to_literal() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "[PATCH 1/2] fix", false),
            thread("b", "Bob", "hello world", false),
        ]));
        view.set_search(Some("[PATCH"));
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].thread.parent.message_id, "a");
    }

    // ── draw ─────────────────────────────────────────────────────────────────

    #[test]
    fn draw_shows_threads_content() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello", false)]));
        let content: String = rendered_lines(&mut view, 60, 5).join("\n");
        assert!(content.contains("Alice"), "got:\n{content}");
    }

    #[test]
    fn draw_shows_search_filters_results() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Hello", false),
            thread("b", "Bob", "World", false),
        ]));
        view.set_search(Some("hello"));
        let content: String = rendered_lines(&mut view, 60, 5).join("\n");
        assert!(content.contains("Alice"), "got:\n{content}");
        assert!(!content.contains("Bob"), "got:\n{content}");
    }

    #[test]
    fn draw_renders_from_and_subject() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello world", false)]));
        let content: String = rendered_lines(&mut view, 80, 5).join("\n");
        assert!(content.contains("Alice"), "got:\n{content}");
        assert!(content.contains("Hello world"), "got:\n{content}");
    }

    #[test]
    fn draw_uses_no_subject_placeholder() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "", false)]));
        let content: String = rendered_lines(&mut view, 80, 5).join("\n");
        assert!(content.contains("(no subject)"), "got:\n{content}");
    }

    #[test]
    fn draw_renders_multiple_threads() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "First", false),
            thread("b", "Bob", "Second", false),
        ]));
        let content: String = rendered_lines(&mut view, 80, 6).join("\n");
        assert!(content.contains("Alice"), "got:\n{content}");
        assert!(content.contains("Bob"), "got:\n{content}");
        assert!(content.contains("First"), "got:\n{content}");
        assert!(content.contains("Second"), "got:\n{content}");
    }

    #[test]
    fn draw_shows_replied_indicator() {
        let email = make_email_with_flags("a", "RS");
        let t = Rc::new(EmailThread {
            parent: email,
            replies: RefCell::new(vec![]),
        });
        let mut view = ThreadsView::new(tlist(vec![t]));
        let content: String = rendered_lines(&mut view, 80, 3).join("\n");
        assert!(
            content.contains('↩'),
            "replied indicator missing:\n{content}"
        );
    }

    #[test]
    fn draw_shows_passed_indicator() {
        let email = make_email_with_flags("a", "PS");
        let t = Rc::new(EmailThread {
            parent: email,
            replies: RefCell::new(vec![]),
        });
        let mut view = ThreadsView::new(tlist(vec![t]));
        let content: String = rendered_lines(&mut view, 80, 3).join("\n");
        assert!(
            content.contains('→'),
            "passed indicator missing:\n{content}"
        );
    }

    #[test]
    fn draw_shows_flagged_indicator() {
        let email = make_email_with_flags("a", "FS");
        let t = Rc::new(EmailThread {
            parent: email,
            replies: RefCell::new(vec![]),
        });
        let mut view = ThreadsView::new(tlist(vec![t]));
        let content: String = rendered_lines(&mut view, 80, 3).join("\n");
        assert!(
            content.contains('★'),
            "flagged indicator missing:\n{content}"
        );
    }

    #[test]
    fn mark_all_read_on_empty_does_not_panic() {
        let view = ThreadsView::new(tlist(vec![]));
        view.mark_all_read();
    }

    #[test]
    fn draw_shows_no_indicators_for_plain_email() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello", false)]));
        let content: String = rendered_lines(&mut view, 80, 3).join("\n");
        assert!(
            !content.contains('↩'),
            "unexpected replied indicator:\n{content}"
        );
        assert!(
            !content.contains('→'),
            "unexpected passed indicator:\n{content}"
        );
        assert!(
            !content.contains('★'),
            "unexpected flagged indicator:\n{content}"
        );
    }

    // ── tree connectors / layout ───────────────────────────────────────────────

    fn prefixes(view: &ThreadsView) -> Vec<String> {
        view.rows.iter().map(tree_prefix).collect()
    }

    #[test]
    fn tree_prefix_draws_connectors() {
        // Tree: A → [B → [C, D], E]
        let b = thread("b", "", "B", false);
        b.replies.borrow_mut().push(thread("c", "", "C", false));
        b.replies.borrow_mut().push(thread("d", "", "D", false));
        let a = thread("a", "", "A", false);
        a.replies.borrow_mut().push(b);
        a.replies.borrow_mut().push(thread("e", "", "E", false));
        let view = ThreadsView::new(tlist(vec![a]));
        assert_eq!(prefixes(&view), ["", "├─ ", "│ ├─ ", "│ └─ ", "└─ "]);
    }

    #[test]
    fn tree_prefix_no_guide_under_last_child() {
        // Tree: A → [B → [C]]
        let b = with_reply(thread("b", "", "B", false), thread("c", "", "C", false));
        let a = with_reply(thread("a", "", "A", false), b);
        let view = ThreadsView::new(tlist(vec![a]));
        assert_eq!(prefixes(&view), ["", "└─ ", "  └─ "]);
    }

    #[test]
    fn tree_prefix_recomputed_after_filter() {
        // Tree: A → [B, C]; filtering out C makes B the last child.
        let a = thread("a", "", "Patch", false);
        a.replies
            .borrow_mut()
            .push(thread("b", "", "Re: Patch", false));
        a.replies.borrow_mut().push(thread("c", "", "Other", false));
        let mut view = ThreadsView::new(tlist(vec![a]));
        view.set_search(Some("patch"));
        assert_eq!(prefixes(&view), ["", "└─ "]);
    }

    #[test]
    fn rows_count_descendants() {
        let b = with_reply(thread("b", "", "B", false), thread("c", "", "C", false));
        let a = with_reply(thread("a", "", "A", false), b);
        let view = ThreadsView::new(tlist(vec![a, thread("d", "", "D", false)]));
        let counts: Vec<u32> = view.rows.iter().map(|r| r.descendants).collect();
        assert_eq!(counts, [2, 1, 0, 0]);
    }

    #[test]
    fn draw_shows_reply_count_on_root_only() {
        let b = with_reply(
            thread("b", "Bob", "Re: Topic", false),
            thread("c", "Carol", "Re: Topic", false),
        );
        let a = with_reply(thread("a", "Alice", "Topic", false), b);
        let mut view = ThreadsView::new(tlist(vec![a]));
        let lines = rendered_lines(&mut view, 80, 3);
        assert!(lines[0].contains("Topic [2]"), "got:\n{}", lines.join("\n"));
        assert!(!lines[1].contains('['), "got:\n{}", lines.join("\n"));
    }

    #[test]
    fn draw_shows_unread_dot() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "Unread", true),
            thread("b", "Bob", "Read", false),
        ]));
        let lines = rendered_lines(&mut view, 80, 2);
        assert!(lines[0].contains('●'), "got:\n{}", lines.join("\n"));
        assert!(!lines[1].contains('●'), "got:\n{}", lines.join("\n"));
    }

    #[test]
    fn draw_marks_selection_with_bar() {
        let mut view = ThreadsView::new(tlist(vec![
            thread("a", "Alice", "First", false),
            thread("b", "Bob", "Second", false),
        ]));
        view.next_email(1);
        let lines = rendered_lines(&mut view, 80, 2);
        assert!(!lines[0].starts_with('▌'));
        assert!(lines[1].starts_with('▌'));
    }

    #[test]
    fn columns_hide_date_on_narrow_width() {
        assert_eq!(Columns::new(60).date, 0);
        assert_eq!(Columns::new(DATE_MIN_WIDTH).date, DATE_W);
    }

    #[test]
    fn columns_fill_width_exactly() {
        for w in [40, 60, 80, 200] {
            let c = Columns::new(w);
            let date = if c.date > 0 { c.date + 1 } else { 0 };
            assert_eq!(UNREAD_W + c.from + 1 + c.subject + 1 + FLAGS_W + date, w);
        }
    }

    #[test]
    fn columns_scale_sender_width() {
        assert_eq!(Columns::new(40).from, 10);
        assert_eq!(Columns::new(100).from, 20);
        assert_eq!(Columns::new(300).from, 24);
    }

    #[test]
    fn draw_shows_scrollbar_only_when_overflowing() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello", false)]));
        let lines = rendered_lines(&mut view, 80, 3);
        assert!(!lines.iter().any(|l| l.ends_with('┃')));

        let emails = (0..20)
            .map(|i| thread(&format!("m{i}"), "x", "s", false))
            .collect();
        let mut view = ThreadsView::new(tlist(emails));
        let lines = rendered_lines(&mut view, 80, 5);
        assert!(lines[0].ends_with('┃'), "got:\n{}", lines.join("\n"));
        view.last_email();
        let lines = rendered_lines(&mut view, 80, 5);
        assert!(lines[4].ends_with('┃'), "got:\n{}", lines.join("\n"));
        assert!(!lines[0].ends_with('┃'), "got:\n{}", lines.join("\n"));
    }

    // ── empty states ─────────────────────────────────────────────────────────

    #[test]
    fn empty_message_explains_active_filter() {
        let mut view = ThreadsView::new(tlist(vec![thread("a", "Alice", "Hello", false)]));
        view.set_search(Some("zzz"));
        assert_eq!(view.empty_message(), "No emails match \"zzz\"");
        view.set_search(None);
        view.set_sender_search(Some("bob"));
        assert_eq!(view.empty_message(), "No emails from \"bob\"");
        view.set_sender_search(None);
        view.toggle_unread();
        assert_eq!(view.empty_message(), "No unread emails");
        view.toggle_unread();
        view.toggle_flagged_only();
        assert_eq!(view.empty_message(), "No flagged emails");
    }

    #[test]
    fn draw_shows_empty_message() {
        let mut view = ThreadsView::new(tlist(vec![]));
        let lines = rendered_lines(&mut view, 40, 5);
        assert_eq!(lines[2].trim(), "No emails");
    }
}
