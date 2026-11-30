// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use crate::core::address::{Address, AddressBook};
use crate::core::config::{self, Config, Mailbox};
use crate::core::maildir::Maildir;
use crate::core::thread::{Email, Flag};
use crate::ui::compose::{self, EmailCompose};
use crate::ui::draw;
use crate::ui::editor::Editor;
use crate::ui::email::EmailView;
use crate::ui::help::{HelpAction, HelpView};
use crate::ui::send::{self, PendingDelivery, SendAction};
use crate::ui::terminal;
use crate::ui::threads::ThreadsView;
use crate::ui::utils;
use arboard::Clipboard;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::{Terminal, backend::CrosstermBackend, widgets::ListState};
use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const POLLING_TIME: u64 = 5;
/// Redraw interval while a background job runs, to animate the spinner.
const SPINNER_TICK: Duration = Duration::from_millis(100);
/// How long a toast notification stays on screen.
const TOAST_DURATION: Duration = Duration::from_secs(3);
const MAX_NOTIFICATION_EMAILS: usize = 5;
const MAX_NOTIFICATION_SUBJECT_LEN: usize = 40;

pub(super) enum SearchMode {
    Off,
    Typing(String),
    Applied,
}

pub(super) enum LastSearch {
    Subject,
    Sender,
}

pub(super) enum MoveMode {
    Off,
    Active {
        /// Index into the filtered labels.
        selected: usize,
        labels: Vec<String>,
        thread: bool,
        /// Filter typed after `/`; `None` when not filtering.
        filter: Option<String>,
    },
}

/// Indices of `labels` matching `filter` (case-insensitive substring).
pub(super) fn filter_labels(labels: &[String], filter: Option<&str>) -> Vec<usize> {
    let needle = filter.unwrap_or_default().to_lowercase();
    labels
        .iter()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains(&needle))
        .map(|(i, _)| i)
        .collect()
}

/// Screen areas recorded during the last draw, used to route mouse clicks.
#[derive(Default)]
pub(super) struct HitAreas {
    pub(super) tab_bar: Rect,
    /// `[start, end)` columns of each tab title, in tab order.
    pub(super) tabs: Vec<(u16, u16)>,
    pub(super) sidebar: Rect,
    pub(super) threads: Rect,
    /// Preview pane, empty when hidden.
    pub(super) preview: Rect,
    /// Area below the tab bar showing the current tab's content.
    pub(super) content: Rect,
}

/// Pane of the main view receiving navigation keys.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Pane {
    #[default]
    List,
    Preview,
}

/// Rows scrolled by Ctrl+D / Ctrl+U in the preview pane.
const PREVIEW_PAGE: u16 = 15;

/// Number of rows moved per mouse wheel step.
const WHEEL_STEP: usize = 3;

/// A short-lived confirmation message shown above the status bar.
pub(super) struct Toast {
    pub(super) message: String,
    expires: Instant,
}

pub(super) enum SendMode {
    Off,
    Active {
        selected: usize,
        actions: Vec<SendAction>,
    },
}

/// The origin of a compose tab, used to set the correct flag when sent.
pub(super) enum ComposeKind {
    New,
    Reply(String),
    Forward(String),
}

pub(super) enum Tab {
    Email(Box<EmailView>, usize),
    Compose(Box<Editor>, ComposeKind, usize),
}

/// A message being sent in the background. Its compose tab is kept here
/// and restored if delivery fails, so the draft is never lost.
pub(super) struct PendingSend {
    delivery: PendingDelivery,
    tab: Tab,
    /// Message-ID of the email replied to or forwarded, and whether it was
    /// forwarded, to flag it once sent.
    origin: Option<(String, bool)>,
}

pub(super) struct PendingSync {
    pub(super) rx: mpsc::Receiver<Option<String>>,
    pub(super) is_manual: bool,
}

pub struct App {
    pub(super) config: Config,
    pub(super) mailboxes: Vec<Mailbox>,
    pub(super) mb_accounts: Vec<usize>,
    pub(super) sidebar_state: ListState,
    /// Widest sidebar so far: the sidebar only grows, so it does not shift
    /// as unread counts gain or lose digits.
    pub(super) sidebar_width: u16,
    pub(super) maildirs: Vec<Maildir>,
    pub(super) threads: Vec<ThreadsView>,
    /// Open tabs. Tab 0 is always the "Kingi" main view; tabs start at index 1.
    pub(super) tabs: Vec<Tab>,
    pub(super) current_tab: usize,
    pub(super) current_mb: usize,
    pending_sync: Option<PendingSync>,
    pub(super) sync_error: Option<String>,
    pending_sends: Vec<PendingSend>,
    /// Quit was requested while messages were still being sent.
    quit_requested: bool,
    /// `Q` was pressed with unsaved drafts open; the next `Q` quits.
    quit_confirm: bool,
    pub(super) search: SearchMode,
    pub(super) sender_search: SearchMode,
    pub(super) last_search: LastSearch,
    pub(super) move_mode: MoveMode,
    pub(super) send_mode: SendMode,
    pub(super) help: Option<HelpView>,
    pub(super) status_error: Option<String>,
    pub(super) toast: Option<Toast>,
    pub(super) hit: HitAreas,
    pub(super) show_preview: bool,
    pub(super) focus: Pane,
    /// Preview of the selected email, keyed by Message-ID. `None` inside
    /// when the email could not be loaded, so it is not retried each frame.
    pub(super) preview: Option<(String, Option<Box<EmailView>>)>,
    terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
    address_books: Vec<AddressBook>,
    clipboard: Option<Clipboard>,
}

impl App {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let mut mailboxes = Vec::new();
        let mut mb_accounts = Vec::new();
        let mut maildirs = Vec::new();
        let mut threads = Vec::new();
        let mut address_books = Vec::new();
        let clipboard = Clipboard::new().ok();

        terminal::set_mouse(config.mouse_enabled());
        utils::set_nerd_fonts(config.nerd_fonts_enabled());
        utils::set_hyperlinks(config.hyperlinks_enabled());
        terminal::enter_terminal()?;
        let backend = CrosstermBackend::new(io::stdout());
        let mut terminal = Terminal::new(backend)?;

        let custom_markers = config.merged_markers();
        let total: usize = config.accounts.iter().map(|a| a.mailboxes.len()).sum();
        let mut loaded = 0usize;

        for (acct_idx, acct) in config.accounts.iter().enumerate() {
            let markers_cache = std::rc::Rc::new(std::cell::RefCell::new(
                crate::ui::markers::MarkersCache::new_at(
                    acct.dir.join("markers_cache"),
                    custom_markers.clone(),
                ),
            ));
            let mut address_book = AddressBook::load_from(acct.dir.join("addresses"));
            let mut addrs = Vec::new();

            for mb in &acct.mailboxes {
                let label = format!("{} / {}", acct.name, mb.label);
                terminal.draw(|frame| draw::draw_startup(frame, &label, loaded, total))?;
                loaded += 1;

                let maildir = Maildir::new(&mb.path).unwrap_or_default();
                for thread in maildir.threads().borrow().iter() {
                    addrs.push(thread.parent.from.clone());
                }
                let tv =
                    ThreadsView::with_markers(maildir.threads(), mb.markers, markers_cache.clone());
                mailboxes.push(mb.clone());
                mb_accounts.push(acct_idx);
                maildirs.push(maildir);
                threads.push(tv);
            }

            address_book.harvest(&addrs);
            address_books.push(address_book);
        }

        let mut sidebar_state = ListState::default();
        sidebar_state.select(draw::sidebar_row_for_mailbox(&config.accounts, 0));
        let show_preview = config.preview_enabled();

        Ok(Self {
            sidebar_state,
            sidebar_width: 0,
            config,
            mailboxes,
            mb_accounts,
            maildirs,
            threads,
            tabs: Vec::new(),
            current_tab: 0,
            current_mb: 0,
            pending_sync: None,
            sync_error: None,
            pending_sends: Vec::new(),
            quit_requested: false,
            quit_confirm: false,
            search: SearchMode::Off,
            sender_search: SearchMode::Off,
            last_search: LastSearch::Subject,
            move_mode: MoveMode::Off,
            send_mode: SendMode::Off,
            help: None,
            status_error: None,
            toast: None,
            hit: HitAreas::default(),
            show_preview,
            focus: Pane::List,
            preview: None,
            terminal: Some(terminal),
            address_books,
            clipboard,
        })
    }

    pub fn run(&mut self) -> anyhow::Result<()> {
        let mut last_sync = Instant::now();
        let interval = if let Some(sync) = &self.config.sync {
            let dur = Duration::from_secs(sync.interval);
            // Force the first sync at startup
            last_sync -= dur;
            Some(dur)
        } else {
            None
        };

        loop {
            if self.pending_sync.is_some() {
                if self.poll_sync() {
                    last_sync = Instant::now();
                }
            } else if let Some(i) = interval
                && last_sync.elapsed() >= i
            {
                self.trigger_sync(false);
            }

            self.poll_sends();
            if self.quit_requested && !self.is_sending() {
                break;
            }

            self.expire_toast();
            let mut terminal = self.terminal.take().unwrap();
            terminal.draw(|frame| draw::draw(frame, self))?;
            self.terminal = Some(terminal);

            if event::poll(self.poll_timeout())? {
                match event::read()? {
                    Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                        if !self.on_key(key) {
                            break;
                        }
                    }
                    Event::Mouse(mouse) => self.handle_mouse(mouse),
                    _ => {}
                }
            }
        }

        self.terminal = None;
        terminal::restore_terminal();

        Ok(())
    }

    /// Load the preview of the selected email if it changed. Previews never
    /// run GPG and do not mark the email as read.
    pub(super) fn refresh_preview(&mut self) {
        let selected = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected());
        let Some(thread) = selected else {
            self.preview = None;
            return;
        };
        let id = &thread.parent.message_id;
        if self.preview.as_ref().is_some_and(|(cur, _)| cur == id) {
            return;
        }
        let view = EmailView::preview(&thread.parent).ok().map(Box::new);
        self.preview = Some((id.clone(), view));
    }

    fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
        if !self.show_preview {
            self.preview = None;
            self.focus = Pane::List;
        }
    }

    /// The loaded preview, if any.
    fn preview_view(&mut self) -> Option<&mut EmailView> {
        match self.preview.as_mut() {
            Some((_, Some(ev))) => Some(ev),
            _ => None,
        }
    }

    fn scroll_preview(&mut self, down: bool, steps: u16) {
        if let Some(ev) = self.preview_view() {
            if down {
                ev.scroll_down(steps);
            } else {
                ev.scroll_up(steps);
            }
        }
    }

    /// Navigation keys scrolling the preview while it has focus. Returns
    /// whether the key was handled.
    fn handle_preview_key(&mut self, key: KeyEvent) -> bool {
        match (key.modifiers, key.code) {
            (_, KeyCode::Char('j') | KeyCode::Down) => self.scroll_preview(true, 1),
            (_, KeyCode::Char('k') | KeyCode::Up) => self.scroll_preview(false, 1),
            (KeyModifiers::CONTROL, KeyCode::Char('d')) | (_, KeyCode::PageDown) => {
                self.scroll_preview(true, PREVIEW_PAGE)
            }
            (KeyModifiers::CONTROL, KeyCode::Char('u')) | (_, KeyCode::PageUp) => {
                self.scroll_preview(false, PREVIEW_PAGE)
            }
            (_, KeyCode::Char('g')) => {
                if let Some(ev) = self.preview_view() {
                    ev.first_line();
                }
            }
            (_, KeyCode::Char('G')) => {
                if let Some(ev) = self.preview_view() {
                    ev.last_line();
                }
            }
            _ => return false,
        }
        true
    }

    /// Handle a key press; returns `false` to quit. Any key other than `Q`
    /// resets the unsaved-drafts confirmation, and any other key cancels a
    /// quit deferred by pending sends, so work started meanwhile (such as a
    /// new draft) is not lost when the sends finish.
    fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.code != KeyCode::Char('Q') {
            self.quit_confirm = false;
        }
        if !self.handle_key(key) {
            return self.request_quit();
        }
        if self.quit_requested {
            self.quit_requested = false;
            self.notify("Quit cancelled");
        }
        true
    }

    /// Whether quitting may go ahead. With unsaved drafts open the first `Q`
    /// only warns, and a second `Q` in a row confirms.
    fn quit_confirmed(&mut self) -> bool {
        let unsaved = self
            .tabs
            .iter()
            .filter(|t| matches!(t, Tab::Compose(ed, _, _) if ed.is_modified()))
            .count();
        if unsaved == 0 || self.quit_confirm {
            return true;
        }
        self.quit_confirm = true;
        let s = if unsaved == 1 { "" } else { "s" };
        self.notify(format!("{unsaved} unsaved draft{s}, press Q again to quit"));
        false
    }

    /// Handle a quit request: quit right away (returns `false`) unless
    /// messages are still being sent, in which case quitting is deferred
    /// until they finish.
    fn request_quit(&mut self) -> bool {
        if !self.is_sending() {
            return false;
        }
        self.quit_requested = true;
        self.notify("Quitting once sending finishes (any key cancels)");
        true
    }

    /// Finish the background deliveries that completed.
    fn poll_sends(&mut self) {
        let mut i = 0;
        while i < self.pending_sends.len() {
            match self.pending_sends[i].delivery.poll() {
                Some(res) => {
                    let pending = self.pending_sends.remove(i);
                    self.finish_send(pending, res);
                }
                None => i += 1,
            }
        }
    }

    /// On success flag the original email; on failure reopen the compose
    /// tab with the error, and cancel a pending quit so it can be retried.
    fn finish_send(&mut self, pending: PendingSend, res: anyhow::Result<()>) {
        if let Err(err) = res {
            self.tabs.push(pending.tab);
            self.current_tab = self.tabs.len();
            self.status_error = Some(format!("{err:#}"));
            self.quit_requested = false;
            return;
        }
        self.notify("Message sent");
        if let Some((id, is_fwd)) = pending.origin {
            let flag = if is_fwd { Flag::Passed } else { Flag::Replied };
            if let Some(thread) = self.maildirs.iter().find_map(|md| md.find_by_id(&id)) {
                thread.parent.mark(flag);
            }
        }
    }

    /// How long to wait for input before redrawing: short while the spinner
    /// animates, and no longer than the remaining toast lifetime.
    fn poll_timeout(&self) -> Duration {
        let timeout = if self.is_syncing() || self.is_sending() {
            SPINNER_TICK
        } else {
            Duration::from_secs(POLLING_TIME)
        };
        match &self.toast {
            Some(t) => timeout.min(t.expires.saturating_duration_since(Instant::now())),
            None => timeout,
        }
    }

    /// Show a toast notification for `TOAST_DURATION`.
    pub(super) fn notify(&mut self, message: impl Into<String>) {
        self.toast = Some(Toast {
            message: message.into(),
            expires: Instant::now() + TOAST_DURATION,
        });
    }

    fn expire_toast(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|t| t.expires <= Instant::now())
        {
            self.toast = None;
        }
    }

    /// Check if a pending sync has completed. Returns `true` when the sync finished.
    pub(super) fn poll_sync(&mut self) -> bool {
        let Some(ref pending) = self.pending_sync else {
            return false;
        };
        match pending.rx.try_recv() {
            Ok(None) => {
                let is_manual = pending.is_manual;
                let mut total_failed = 0;
                let mut new_per_mailbox: Vec<Vec<Email>> = Vec::with_capacity(self.maildirs.len());
                for maildir in &mut self.maildirs {
                    let (failed, new_emails) = maildir.sync_new();
                    total_failed += failed;
                    new_per_mailbox.push(new_emails);
                }
                for tv in &mut self.threads {
                    tv.invalidate();
                }
                // Notify per mailbox if new emails arrived
                for (i, new_emails) in new_per_mailbox.iter().enumerate() {
                    if !new_emails.is_empty() && self.mailboxes[i].notifications {
                        let acct_idx = self.mb_accounts[i];
                        let acct_name = &self.config.accounts[acct_idx].name;
                        let label = format!("{acct_name}: {}", self.mailboxes[i].label);
                        let (summary, body) = format_notification(&label, new_emails);
                        let icon = resolve_notification_icon(&[
                            "mail-message",
                            "mail-message-symbolic",
                            "mail-unread",
                            "mail-unread-symbolic",
                        ]);
                        let _ = notify_rust::Notification::new()
                            .summary(&summary)
                            .body(&body)
                            .icon(&icon)
                            .show();
                    }
                }
                self.sync_error = None;
                if total_failed > 0 {
                    let msg = format!("{total_failed} email(s) failed to load");
                    if is_manual {
                        self.status_error = Some(msg);
                    } else {
                        self.sync_error = Some(msg);
                    }
                } else if is_manual {
                    self.status_error = None;
                    self.notify("Mail synced");
                }
                self.pending_sync = None;
                true
            }
            Ok(Some(err)) => {
                let is_manual = pending.is_manual;
                // Failed - still refresh UI to show current state
                let mut total_failed = 0;
                for maildir in &mut self.maildirs {
                    total_failed += maildir.sync();
                }
                for tv in &mut self.threads {
                    tv.invalidate();
                }
                let msg = if total_failed > 0 {
                    format!("sync: {err}; {total_failed} email(s) failed to load")
                } else {
                    format!("sync: {err}")
                };
                if is_manual {
                    self.status_error = Some(msg.clone());
                }
                self.sync_error = Some(msg);
                self.pending_sync = None;
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending_sync = None;
                true
            }
        }
    }

    /// Handle a mouse event: clicks select tabs, mailboxes and emails
    /// (clicking the selected email opens it) and the wheel scrolls.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let pos = Position::new(mouse.column, mouse.row);
        let click = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        if self.status_error.is_some() {
            if click {
                self.status_error = None;
            }
            return;
        }
        let modal = self.help.is_some()
            || matches!(self.move_mode, MoveMode::Active { .. })
            || matches!(self.send_mode, SendMode::Active { .. })
            || matches!(self.search, SearchMode::Typing(_))
            || matches!(self.sender_search, SearchMode::Typing(_));
        if modal {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.mouse_scroll(pos, true),
            MouseEventKind::ScrollUp => self.mouse_scroll(pos, false),
            _ if click => self.mouse_click(pos),
            _ => {}
        }
    }

    fn mouse_scroll(&mut self, pos: Position, down: bool) {
        if self.current_tab == 0 {
            if self.hit.sidebar.contains(pos) {
                if down {
                    self.next_mailbox();
                } else {
                    self.prev_mailbox();
                }
            } else if self.hit.preview.contains(pos) {
                self.scroll_preview(down, WHEEL_STEP as u16);
            } else if self.hit.threads.contains(pos)
                && let Some(tv) = self.threads.get_mut(self.current_mb)
            {
                if down {
                    tv.next_email(WHEEL_STEP);
                } else {
                    tv.prev_email(WHEEL_STEP);
                }
            }
        } else if self.hit.content.contains(pos)
            && let Some(Tab::Email(ev, _)) = self.tabs.get_mut(self.current_tab - 1)
        {
            if down {
                ev.scroll_down(WHEEL_STEP as u16);
            } else {
                ev.scroll_up(WHEEL_STEP as u16);
            }
        }
    }

    fn mouse_click(&mut self, pos: Position) {
        if self.hit.tab_bar.contains(pos) {
            if let Some(i) = self
                .hit
                .tabs
                .iter()
                .position(|&(start, end)| (start..end).contains(&pos.x))
            {
                self.current_tab = i;
            }
            return;
        }
        if self.current_tab != 0 {
            return;
        }
        if self.hit.preview.contains(pos) {
            self.focus = Pane::Preview;
        } else if self.hit.threads.contains(pos) {
            self.focus = Pane::List;
        }
        if self.hit.sidebar.contains(pos) {
            let row = self.sidebar_state.offset() + (pos.y - self.hit.sidebar.y) as usize;
            if let Some(mb) = draw::mailbox_for_sidebar_row(&self.config.accounts, row) {
                self.current_mb = mb;
            }
        } else if self.hit.threads.contains(pos)
            && let Some(tv) = self.threads.get_mut(self.current_mb)
            && tv.click_row((pos.y - self.hit.threads.y) as usize)
        {
            self.open_selected_email();
        }
    }

    /// Handle a key event. Returns `false` when the app should quit.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.status_error.is_some() {
            self.status_error = None;
            return true;
        }

        if let Some(ref mut hv) = self.help {
            if hv.on_key(key) == HelpAction::Close {
                self.help = None;
            }
            return true;
        }

        if matches!(self.send_mode, SendMode::Active { .. }) {
            self.handle_send_key(key);
            return true;
        }

        match (key.modifiers, key.code) {
            (KeyModifiers::CONTROL, KeyCode::Char('n')) => {
                self.next_tab();
                return true;
            }
            (KeyModifiers::CONTROL, KeyCode::Char('p')) => {
                self.prev_tab();
                return true;
            }
            _ => {}
        }

        if matches!(self.search, SearchMode::Typing(_)) {
            self.handle_search_key(key);
            return true;
        }

        if matches!(self.sender_search, SearchMode::Typing(_)) {
            self.handle_sender_search_key(key);
            return true;
        }

        if matches!(self.move_mode, MoveMode::Active { .. }) {
            self.handle_move_key(key);
            return true;
        }

        if self.current_tab == 0 {
            self.handle_main_key(key)
        } else {
            self.handle_tab_key(key)
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) -> bool {
        if self.focus == Pane::Preview && self.handle_preview_key(key) {
            return true;
        }
        match (key.modifiers, key.code) {
            (_, KeyCode::Tab) if self.show_preview => {
                self.focus = match self.focus {
                    Pane::List => Pane::Preview,
                    Pane::Preview => Pane::List,
                };
            }
            (_, KeyCode::Char('Q')) => {
                if self.quit_confirmed() {
                    return false;
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('s')) => self.trigger_sync(true),
            (KeyModifiers::CONTROL, KeyCode::Char('a')) => {
                if let Some(tv) = self.threads.get(self.current_mb) {
                    tv.mark_all_read();
                    self.notify("Marked all as read");
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('f')) => self.toggle_flagged_thread(),
            (KeyModifiers::CONTROL, KeyCode::Char('x')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.toggle_merged();
                }
            }
            (_, KeyCode::Char('D')) => self.delete_selected_thread(),
            (_, KeyCode::Char('V')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.toggle_unread();
                }
            }
            (_, KeyCode::Char('F')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.toggle_flagged_only();
                }
            }
            (_, KeyCode::Char('s')) => {
                let idx = self.current_mb;
                if let Some(md) = self.maildirs.get_mut(idx) {
                    md.set_sort_order(md.sort_order().toggle());
                    if let Some(tv) = self.threads.get_mut(idx) {
                        tv.invalidate();
                    }
                }
            }
            (_, KeyCode::Char('J')) => self.next_mailbox(),
            (_, KeyCode::Char('K')) => self.prev_mailbox(),
            (_, KeyCode::Char('j') | KeyCode::Down) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.next_email(1);
                }
            }
            (_, KeyCode::Char('k') | KeyCode::Up) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.prev_email(1);
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('d')) | (_, KeyCode::PageDown) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.next_email(15);
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('u')) | (_, KeyCode::PageUp) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.prev_email(15);
                }
            }
            (_, KeyCode::Char('g')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.first_email();
                }
            }
            (_, KeyCode::Char('G')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.last_email();
                }
            }
            (_, KeyCode::Enter) => self.open_selected_email(),
            (_, KeyCode::Char('p')) => self.toggle_preview(),
            (KeyModifiers::CONTROL, KeyCode::Char('e')) => self.scroll_preview(true, 1),
            (KeyModifiers::CONTROL, KeyCode::Char('y')) => self.scroll_preview(false, 1),
            (_, KeyCode::Char('/')) => {
                let prev = self
                    .threads
                    .get(self.current_mb)
                    .and_then(|tv| tv.search())
                    .unwrap_or("")
                    .to_string();
                self.search = SearchMode::Typing(prev);
            }
            (_, KeyCode::Char('\\')) => {
                let prev = self
                    .threads
                    .get(self.current_mb)
                    .and_then(|tv| tv.sender_search())
                    .unwrap_or("")
                    .to_string();
                self.sender_search = SearchMode::Typing(prev);
            }
            (_, KeyCode::Esc) => {
                if matches!(self.last_search, LastSearch::Sender)
                    && matches!(self.sender_search, SearchMode::Applied)
                {
                    self.reset_sender_search();
                    self.last_search = LastSearch::Subject;
                } else if matches!(self.search, SearchMode::Applied) {
                    self.reset_search();
                    self.last_search = LastSearch::Sender;
                } else if matches!(self.sender_search, SearchMode::Applied) {
                    self.reset_sender_search();
                }
            }
            (_, KeyCode::Char('v')) => self.toggle_read(),
            (_, KeyCode::Char('m')) => {
                if self
                    .threads
                    .get(self.current_mb)
                    .and_then(|tv| tv.selected())
                    .is_some()
                {
                    self.activate_move_mode(false);
                }
            }
            (_, KeyCode::Char('M')) => {
                if self
                    .threads
                    .get(self.current_mb)
                    .and_then(|tv| tv.selected())
                    .is_some()
                {
                    self.activate_move_mode(true);
                }
            }
            (_, KeyCode::Char('C')) => self.compose(),
            (_, KeyCode::Char('r')) => self.open_reply_from_thread(false),
            (_, KeyCode::Char('R')) => self.open_reply_from_thread(true),
            (_, KeyCode::Char('f')) => self.open_forward_from_thread(),
            (_, KeyCode::Char(c @ '0'..='9')) => self.open_quick_reply_from_thread(c),
            (_, KeyCode::Char('?')) => self.help = Some(HelpView::new()),
            _ => {}
        }
        true
    }

    fn handle_tab_key(&mut self, key: KeyEvent) -> bool {
        let ei = self.current_tab.saturating_sub(1);
        if ei >= self.tabs.len() {
            return true;
        }
        match self.tabs[ei] {
            Tab::Email(_, _) => self.handle_email_tab_key(key, ei),
            Tab::Compose(_, _, _) => self.handle_compose_tab_key(key, ei),
        }
        true
    }

    fn handle_compose_tab_key(&mut self, key: KeyEvent, ei: usize) {
        if let Tab::Compose(ref mut ed, _, acct_idx) = self.tabs[ei] {
            match ed.attachment_key(key) {
                Ok(true) => return,
                Err(err) => {
                    self.status_error = Some(format!("{err:#}"));
                    return;
                }
                Ok(false) => {}
            }
            match (key.modifiers, key.code) {
                (KeyModifiers::CONTROL, KeyCode::Char('q')) => {
                    let has_drafts = self
                        .mailboxes
                        .iter()
                        .enumerate()
                        .any(|(i, mb)| self.mb_accounts[i] == acct_idx && mb.is_drafts());
                    let actions = if has_drafts {
                        vec![SendAction::Send, SendAction::SaveDraft, SendAction::Discard]
                    } else {
                        vec![SendAction::Send, SendAction::Discard]
                    };
                    self.send_mode = SendMode::Active {
                        selected: 0,
                        actions,
                    };
                }
                _ => {
                    let refresh = ed.on_key(key);
                    if refresh && let Some(ab) = self.address_books.get(acct_idx) {
                        ed.update_autocomplete(ab);
                    }
                }
            }
        }
    }

    fn handle_send_key(&mut self, key: KeyEvent) {
        let SendMode::Active {
            ref mut selected,
            ref actions,
        } = self.send_mode
        else {
            return;
        };
        let count = actions.len();
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                *selected = (*selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => {
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Esc => {
                self.send_mode = SendMode::Off;
            }
            KeyCode::Enter => {
                let sel = *selected;
                let action = actions[sel].clone();
                self.send_mode = SendMode::Off;
                self.execute_send_action(&action);
            }
            _ => {}
        }
    }

    fn execute_send_action(&mut self, action: &SendAction) {
        let ei = self.current_tab.saturating_sub(1);
        let (draft, kind_id, acct_idx) =
            if let Some(Tab::Compose(ed, kind, acct_idx)) = self.tabs.get(ei) {
                let id = match kind {
                    ComposeKind::Reply(id) | ComposeKind::Forward(id) => Some(id.clone()),
                    ComposeKind::New => None,
                };
                let is_fwd = matches!(kind, ComposeKind::Forward(_));
                (ed.draft(), id.map(|i| (i, is_fwd)), *acct_idx)
            } else {
                return;
            };

        match action {
            SendAction::Send => {
                let mut addrs = draft.to.clone();
                addrs.extend(draft.cc.clone());
                if let Some(ab) = self.address_books.get_mut(acct_idx) {
                    ab.harvest(&addrs);
                }
                let smtp = &self.config.accounts[acct_idx].smtp;
                match send::start_send(smtp, &draft) {
                    // The message could not be built: keep editing.
                    Err(err) => self.status_error = Some(format!("{err:#}")),
                    Ok(delivery) => {
                        if let Some(tab) = self.take_current_tab() {
                            self.pending_sends.push(PendingSend {
                                delivery,
                                tab,
                                origin: kind_id,
                            });
                        }
                    }
                }
                return;
            }
            SendAction::SaveDraft => {
                let drafts_idx = self
                    .mailboxes
                    .iter()
                    .enumerate()
                    .position(|(i, mb)| self.mb_accounts[i] == acct_idx && mb.is_drafts());
                if let Some(idx) = drafts_idx {
                    let smtp = &self.config.accounts[acct_idx].smtp;
                    let from = Address::new(smtp.name.as_deref().unwrap_or(""), &smtp.username);
                    let content = match draft.to_rfc2822(&from.full()) {
                        Ok(content) => content,
                        Err(err) => {
                            self.status_error = Some(format!("{err:#}"));
                            return;
                        }
                    };
                    if let Some(md) = self.maildirs.get_mut(idx) {
                        if let Err(e) = md.write_email(&content) {
                            self.status_error = Some(format!("{e:#?}"));
                            return;
                        } else {
                            let _ = md.sync();
                            if let Some(tv) = self.threads.get_mut(idx) {
                                tv.invalidate();
                            }
                            self.notify("Draft saved");
                        }
                    } else {
                        self.status_error = Some("Drafts mailbox is unavailable".to_string());
                        return;
                    }
                } else {
                    self.status_error = Some("No Drafts mailbox configured".to_string());
                    return;
                }
            }
            SendAction::Discard => self.notify("Draft discarded"),
        }
        self.close_current_tab();
    }

    fn handle_email_tab_key(&mut self, key: KeyEvent, ei: usize) {
        if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
            match ev.attachment_key(key) {
                Ok(true) => return,
                Err(err) => {
                    self.status_error = Some(format!("{err:#}"));
                    return;
                }
                Ok(false) => {}
            }
        }
        match (key.modifiers, key.code) {
            (_, KeyCode::Char('q')) => self.close_current_tab(),
            (KeyModifiers::CONTROL, KeyCode::Char('s')) => self.trigger_sync(true),
            (_, KeyCode::Char('J')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.next_email(1);
                }
                self.open_selected_email();
            }
            (_, KeyCode::Char('K')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.prev_email(1);
                }
                self.open_selected_email();
            }
            (_, KeyCode::Char('j') | KeyCode::Down) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.scroll_down(1);
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('d')) | (_, KeyCode::PageDown) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.scroll_down(15);
                }
            }
            (_, KeyCode::Char('k') | KeyCode::Up) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.scroll_up(1);
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('u')) | (_, KeyCode::PageUp) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.scroll_up(15);
                }
            }
            (_, KeyCode::Char('g')) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.first_line();
                }
            }
            (_, KeyCode::Char('G')) => {
                if let Some(Tab::Email(ev, _)) = self.tabs.get_mut(ei) {
                    ev.last_line();
                }
            }
            (KeyModifiers::CONTROL, KeyCode::Char('f')) => self.toggle_flagged_thread(),
            (KeyModifiers::CONTROL, KeyCode::Char('x')) => {
                if let Some(tv) = self.threads.get_mut(self.current_mb) {
                    tv.toggle_merged();
                }
            }
            (_, KeyCode::Char('m')) => self.activate_move_mode(false),
            (_, KeyCode::Char('M')) => self.activate_move_mode(true),
            (_, KeyCode::Char('D')) => self.delete_current_tab_email(),
            (_, KeyCode::Char('r')) => self.open_reply_from_tab(false),
            (_, KeyCode::Char('R')) => self.open_reply_from_tab(true),
            (_, KeyCode::Char('f')) => self.open_forward_from_tab(),
            (_, KeyCode::Char(c @ '0'..='9')) => self.open_quick_reply_from_tab(c),
            (_, KeyCode::Char('?')) => self.help = Some(HelpView::new()),
            (_, KeyCode::Char('Y')) => {
                let raw = match self.tabs.get(ei) {
                    Some(Tab::Email(ev, _)) => Some(ev.raw_body().to_string()),
                    _ => None,
                };
                if let Some(raw) = raw {
                    match self.copy_to_clipboard(&raw) {
                        Ok(()) => self.notify("Copied body to clipboard"),
                        Err(e) => self.status_error = Some(format!("clipboard: {e:#?}")),
                    }
                }
            }
            _ => {}
        }
    }

    fn reset_search(&mut self) {
        self.search = SearchMode::Off;
        if let Some(tv) = self.threads.get_mut(self.current_mb) {
            tv.set_search(None);
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        let SearchMode::Typing(ref mut input) = self.search else {
            return;
        };
        match key.code {
            KeyCode::Char(c) => input.push(c),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let query = std::mem::take(input);
                self.search = if query.is_empty() {
                    SearchMode::Off
                } else {
                    self.last_search = LastSearch::Subject;
                    SearchMode::Applied
                };
                return;
            }
            KeyCode::Esc => {
                self.reset_search();
                return;
            }
            _ => return,
        }
        // Live filter as user types
        let SearchMode::Typing(ref input) = self.search else {
            return;
        };
        if let Some(tv) = self.threads.get_mut(self.current_mb) {
            if input.is_empty() {
                tv.set_search(None);
            } else {
                tv.set_search(Some(input));
            }
        }
    }

    fn reset_sender_search(&mut self) {
        self.sender_search = SearchMode::Off;
        if let Some(tv) = self.threads.get_mut(self.current_mb) {
            tv.set_sender_search(None);
        }
    }

    fn handle_sender_search_key(&mut self, key: KeyEvent) {
        let SearchMode::Typing(ref mut input) = self.sender_search else {
            return;
        };
        match key.code {
            KeyCode::Char(c) => input.push(c),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let query = std::mem::take(input);
                self.sender_search = if query.is_empty() {
                    SearchMode::Off
                } else {
                    self.last_search = LastSearch::Sender;
                    SearchMode::Applied
                };
                return;
            }
            KeyCode::Esc => {
                self.reset_sender_search();
                return;
            }
            _ => return,
        }
        let SearchMode::Typing(ref input) = self.sender_search else {
            return;
        };
        if let Some(tv) = self.threads.get_mut(self.current_mb) {
            if input.is_empty() {
                tv.set_sender_search(None);
            } else {
                tv.set_sender_search(Some(input));
            }
        }
    }

    fn toggle_read(&mut self) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        if thread.parent.is_unread() {
            thread.parent.mark(Flag::Seen);
        } else {
            thread.parent.mark(Flag::Unseen);
        }
    }

    fn toggle_flagged_thread(&mut self) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        if thread.parent.has_mark(Flag::Flagged) {
            thread.parent.clear_mark(Flag::Flagged);
        } else {
            thread.parent.mark(Flag::Flagged);
        }
    }

    fn current_account_idx(&self) -> usize {
        self.mb_accounts.get(self.current_mb).copied().unwrap_or(0)
    }

    fn delete_selected_thread(&mut self) {
        let acct_idx = self.current_account_idx();
        let trash_idx = self.trash_idx(acct_idx);
        if let Some(idx) = trash_idx
            && idx != self.current_mb
        {
            self.move_selected_email(idx);
            return;
        }

        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        let id = thread.parent.message_id.clone();
        self.maildirs[self.current_mb].remove_by_id(&id);
        self.threads[self.current_mb].invalidate();
        self.notify("Email deleted");
    }

    fn delete_current_tab_email(&mut self) {
        let ei = self.current_tab.saturating_sub(1);
        let Some(Tab::Email(ev, acct_idx)) = self.tabs.get(ei) else {
            return;
        };
        let id = ev.message_id().to_string();
        let acct_idx = *acct_idx;
        let trash_idx = self.trash_idx(acct_idx);

        if let Some(trash_idx) = trash_idx {
            // Find which mailbox in this account owns this email and move it to trash.
            if let Some(src_idx) =
                self.maildirs.iter().enumerate().position(|(i, md)| {
                    self.mb_accounts[i] == acct_idx && md.find_by_id(&id).is_some()
                })
                && src_idx != trash_idx
            {
                self.move_email_by_id(&id, src_idx, trash_idx);
                self.close_current_tab();
                return;
            }
        }

        // No trash folder, already in trash, or not found — permanently delete.
        for (maildir, tv) in self.maildirs.iter_mut().zip(self.threads.iter_mut()) {
            maildir.remove_by_id(&id);
            tv.invalidate();
        }
        self.close_current_tab();
        self.notify("Email deleted");
    }

    pub fn is_syncing(&self) -> bool {
        self.pending_sync.is_some()
    }

    pub fn is_sending(&self) -> bool {
        !self.pending_sends.is_empty()
    }

    fn trigger_sync(&mut self, is_manual: bool) {
        if let Some(ref mut pending) = self.pending_sync {
            if is_manual {
                pending.is_manual = true;
            }
            return;
        }

        if let Some(sync_cfg) = &self.config.sync {
            let (tx, rx) = mpsc::channel();
            let cmd = sync_cfg.command.clone();
            let timeout = sync_cfg.timeout_duration();

            self.pending_sync = Some(PendingSync { rx, is_manual });

            std::thread::spawn(move || {
                let result = run_sync_command(&cmd, timeout);
                let _ = tx.send(result);
            });
        }
    }

    fn tab_count(&self) -> usize {
        1 + self.tabs.len()
    }

    fn open_selected_email(&mut self) {
        let thread = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected());
        let Some(thread) = thread else { return };
        let acct_idx = self.current_account_idx();
        let is_drafts = self
            .mailboxes
            .get(self.current_mb)
            .is_some_and(|mb| mb.is_drafts());
        if is_drafts {
            let restored = thread.parent.to_draft().and_then(|draft| {
                let msg = thread.parent.to_message()?;
                Ok((
                    draft,
                    crate::core::attachment::Attachment::from_message(&msg),
                ))
            });
            match restored {
                Ok((draft, attachments)) => {
                    let mut editor = Editor::new(&draft);
                    editor.attachments = attachments;
                    self.tabs
                        .push(Tab::Compose(Box::new(editor), ComposeKind::New, acct_idx));
                    self.current_tab = self.tabs.len();
                }
                Err(e) => self.status_error = Some(format!("{e:#?}")),
            }
        } else {
            thread.parent.mark(Flag::Seen);
            self.open_email(&thread.parent, acct_idx);
        }
    }

    fn open_email(&mut self, email: &Email, acct_idx: usize) {
        if self.current_tab == 0 {
            // Main view: switch to existing tab or append a new one.
            if let Some(i) = self
                .tabs
                .iter()
                .position(|t| matches!(t, Tab::Email(ev, _) if ev.message_id() == email.message_id))
            {
                self.current_tab = i + 1;
                return;
            }
        }

        // Suspend / restore the TUI around GPG calls so that pinentry-curses
        // (or any other terminal-based pinentry) can access the terminal.
        let mut before_gpg = terminal::restore_terminal;
        let mut after_gpg = || {
            let _ = terminal::enter_terminal();
        };

        let gpg_binary = self.config.gpg_binary().to_string();
        if self.current_tab == 0 {
            if let Ok(ev) = EmailView::new(email, &gpg_binary, &mut before_gpg, &mut after_gpg) {
                self.tabs.push(Tab::Email(Box::new(ev), acct_idx));
                self.current_tab = self.tabs.len();
            }
        } else {
            let ei = self.current_tab.saturating_sub(1);
            if let Ok(ev) = EmailView::new(email, &gpg_binary, &mut before_gpg, &mut after_gpg)
                && let Some(slot) = self.tabs.get_mut(ei)
            {
                *slot = Tab::Email(Box::new(ev), acct_idx);
            }
        }

        // Force a full redraw in case the TUI was suspended for pinentry.
        if let Some(ref mut t) = self.terminal {
            let _ = t.clear();
        }
    }

    fn close_current_tab(&mut self) {
        self.take_current_tab();
    }

    /// Remove the current tab and return it. The Kingi tab cannot be removed.
    fn take_current_tab(&mut self) -> Option<Tab> {
        if self.current_tab == 0 {
            return None;
        }
        let tab = self.tabs.remove(self.current_tab - 1);
        if self.current_tab >= self.tab_count() {
            self.current_tab -= 1;
        }
        // else: current_tab now points to the next tab
        Some(tab)
    }

    fn account_signature(&self, acct_idx: usize) -> Option<String> {
        self.config
            .accounts
            .get(acct_idx)
            .and_then(|a| a.load_signature())
    }

    fn account_username(&self, acct_idx: usize) -> &str {
        self.config
            .accounts
            .get(acct_idx)
            .map(|a| a.smtp.username.as_str())
            .unwrap_or("")
    }

    fn compose(&mut self) {
        let acct_idx = self.current_account_idx();
        let sig = self.account_signature(acct_idx);
        self.open_editor(
            compose::compose_draft(sig.as_deref()),
            ComposeKind::New,
            acct_idx,
        );
    }

    fn open_reply_from_thread(&mut self, quote: bool) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        let acct_idx = self.current_account_idx();
        let id = thread.parent.message_id.clone();
        let sig = self.account_signature(acct_idx);
        let username = self.account_username(acct_idx).to_string();
        match thread.parent.reply_draft(quote, &username, sig.as_deref()) {
            Ok(draft) => self.open_editor(draft, ComposeKind::Reply(id), acct_idx),
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_reply_from_tab(&mut self, quote: bool) {
        let ei = self.current_tab.saturating_sub(1);
        let Some(Tab::Email(ev, acct_idx)) = self.tabs.get(ei) else {
            return;
        };
        let acct_idx = *acct_idx;
        let path = ev.path().to_path_buf();
        let sig = self.account_signature(acct_idx);
        let username = self.account_username(acct_idx).to_string();
        match Email::from_file(&path) {
            Ok(email) => {
                let id = email.message_id.clone();
                match email.reply_draft(quote, &username, sig.as_deref()) {
                    Ok(draft) => self.open_editor(draft, ComposeKind::Reply(id), acct_idx),
                    Err(e) => self.status_error = Some(format!("{e:#?}")),
                }
            }
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_quick_reply_from_thread(&mut self, key: char) {
        let n = key as u8 - b'0';
        let Some(template) = config::load_reply_template(n) else {
            return;
        };
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        let acct_idx = self.current_account_idx();
        let id = thread.parent.message_id.clone();
        let sig = self.account_signature(acct_idx);
        let username = self.account_username(acct_idx).to_string();
        match thread
            .parent
            .quick_reply_draft(&template, &username, sig.as_deref())
        {
            Ok(draft) => self.open_editor(draft, ComposeKind::Reply(id), acct_idx),
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_quick_reply_from_tab(&mut self, key: char) {
        let n = key as u8 - b'0';
        let Some(template) = config::load_reply_template(n) else {
            return;
        };
        let ei = self.current_tab.saturating_sub(1);
        let Some(Tab::Email(ev, acct_idx)) = self.tabs.get(ei) else {
            return;
        };
        let acct_idx = *acct_idx;
        let path = ev.path().to_path_buf();
        let sig = self.account_signature(acct_idx);
        let username = self.account_username(acct_idx).to_string();
        match Email::from_file(&path) {
            Ok(email) => {
                let id = email.message_id.clone();
                match email.quick_reply_draft(&template, &username, sig.as_deref()) {
                    Ok(draft) => self.open_editor(draft, ComposeKind::Reply(id), acct_idx),
                    Err(e) => self.status_error = Some(format!("{e:#?}")),
                }
            }
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_forward_from_thread(&mut self) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        let acct_idx = self.current_account_idx();
        let id = thread.parent.message_id.clone();
        let sig = self.account_signature(acct_idx);
        match thread.parent.forward_draft(sig.as_deref()) {
            Ok(draft) => self.open_editor(draft, ComposeKind::Forward(id), acct_idx),
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_forward_from_tab(&mut self) {
        let ei = self.current_tab.saturating_sub(1);
        let Some(Tab::Email(ev, acct_idx)) = self.tabs.get(ei) else {
            return;
        };
        let acct_idx = *acct_idx;
        let path = ev.path().to_path_buf();
        let sig = self.account_signature(acct_idx);
        match Email::from_file(&path) {
            Ok(email) => {
                let id = email.message_id.clone();
                match email.forward_draft(sig.as_deref()) {
                    Ok(draft) => self.open_editor(draft, ComposeKind::Forward(id), acct_idx),
                    Err(e) => self.status_error = Some(format!("{e:#?}")),
                }
            }
            Err(e) => self.status_error = Some(format!("{e:#?}")),
        }
    }

    fn open_editor(&mut self, draft: String, kind: ComposeKind, acct_idx: usize) {
        self.tabs
            .push(Tab::Compose(Box::new(Editor::new(&draft)), kind, acct_idx));
        self.current_tab = self.tabs.len();
    }

    fn next_tab(&mut self) {
        self.current_tab = self.current_tab.saturating_add(1) % self.tab_count();
    }

    fn prev_tab(&mut self) {
        let total = self.tab_count();
        self.current_tab = (self.current_tab + total.saturating_sub(1)) % total;
    }

    fn next_mailbox(&mut self) {
        self.current_mb = self
            .current_mb
            .saturating_add(1)
            .min(self.maildirs.len().saturating_sub(1));
    }

    fn prev_mailbox(&mut self) {
        self.current_mb = self.current_mb.saturating_sub(1);
    }

    fn move_targets(&self) -> impl Iterator<Item = (usize, &Mailbox)> {
        let current = self.current_mb;
        let acct_idx = self.current_account_idx();
        self.mailboxes.iter().enumerate().filter(move |(i, mb)| {
            self.mb_accounts[*i] == acct_idx && *i != current && !mb.is_drafts()
        })
    }

    fn activate_move_mode(&mut self, thread: bool) {
        let targets: Vec<(usize, String)> = self
            .move_targets()
            .map(|(i, mb)| (i, mb.label.clone()))
            .collect();
        if !targets.is_empty() {
            let labels = targets.iter().map(|(_, l)| l.clone()).collect();
            self.move_mode = MoveMode::Active {
                selected: 0,
                labels,
                thread,
                filter: None,
            };
        }
    }

    fn handle_move_key(&mut self, key: KeyEvent) {
        let MoveMode::Active {
            ref mut selected,
            ref labels,
            thread,
            ref mut filter,
        } = self.move_mode
        else {
            return;
        };
        let matches = filter_labels(labels, filter.as_deref());
        let typing = filter.is_some();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Down => *selected = (*selected + 1).min(matches.len().saturating_sub(1)),
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Char('j') if !typing => {
                *selected = (*selected + 1).min(matches.len().saturating_sub(1));
            }
            KeyCode::Char('k') if !typing => *selected = selected.saturating_sub(1),
            KeyCode::Char('/') if !typing => {
                *filter = Some(String::new());
                *selected = 0;
            }
            KeyCode::Char(c) if typing && !ctrl => {
                filter.get_or_insert_default().push(c);
                *selected = 0;
            }
            KeyCode::Backspace if typing => {
                filter.get_or_insert_default().pop();
                *selected = 0;
            }
            KeyCode::Esc if typing => {
                *filter = None;
                *selected = 0;
            }
            KeyCode::Enter => {
                let label_idx = matches.get(*selected).copied();
                self.move_mode = MoveMode::Off;
                let target_idx = label_idx.and_then(|n| self.move_targets().nth(n).map(|(i, _)| i));
                if let Some(idx) = target_idx {
                    if thread {
                        self.move_selected_thread(idx);
                    } else {
                        self.move_selected_email(idx);
                    }
                }
            }
            KeyCode::Esc => self.move_mode = MoveMode::Off,
            _ => {}
        }
    }

    fn trash_idx(&self, acct_idx: usize) -> Option<usize> {
        self.mailboxes
            .iter()
            .enumerate()
            .position(|(i, mb)| self.mb_accounts[i] == acct_idx && mb.is_trash())
    }

    fn move_email_by_id(&mut self, message_id: &str, src_idx: usize, target_idx: usize) {
        // Sync first so in-memory paths match disk (mbsync may have
        // renamed files since we last loaded them).
        let _ = self.maildirs[src_idx].sync();
        self.threads[src_idx].invalidate();

        let path = match self.maildirs[src_idx].find_by_id(message_id) {
            Some(t) => t.parent.path().clone(),
            None => return,
        };

        let target_dir = self.maildirs[target_idx].path().to_string();
        let target_cur = std::path::Path::new(&target_dir).join("cur");
        let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let dest = target_cur.join(crate::core::maildir::sanitize_filename(filename));

        if let Err(e) = std::fs::create_dir_all(&target_cur).and_then(|_| {
            std::fs::rename(&path, &dest)
                .or_else(|_| std::fs::copy(&path, &dest).and_then(|_| std::fs::remove_file(&path)))
        }) {
            self.status_error = Some(format!("{e:#?}"));
            return;
        }

        self.maildirs[src_idx].remove(&path);
        self.maildirs[src_idx].invalidate();
        self.threads[src_idx].invalidate();

        let _ = self.maildirs[target_idx].sync();
        self.threads[target_idx].invalidate();
        self.notify(format!("Moved to {}", self.mailboxes[target_idx].label));
    }

    fn move_selected_email(&mut self, target_mb_idx: usize) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected())
        else {
            return;
        };
        let message_id = thread.parent.message_id.clone();
        self.move_email_by_id(&message_id, self.current_mb, target_mb_idx);
    }

    fn move_selected_thread(&mut self, target_mb_idx: usize) {
        let Some(thread) = self
            .threads
            .get(self.current_mb)
            .and_then(|tv| tv.selected_root())
        else {
            return;
        };

        let root_id = thread.parent.message_id.clone();

        // Sync first so in-memory paths match disk (mbsync may have
        // renamed files since we last loaded them).
        let _ = self.maildirs[self.current_mb].sync();
        self.threads[self.current_mb].invalidate();

        let root_path = match self.maildirs[self.current_mb].find_by_id(&root_id) {
            Some(t) => t.parent.path().clone(),
            None => return,
        };
        let all_paths = self.maildirs[self.current_mb].thread_paths(&root_id);

        if all_paths.is_empty() {
            return;
        }

        let target_dir = self.maildirs[target_mb_idx].path().to_string();
        let target_cur = std::path::Path::new(&target_dir).join("cur");
        if let Err(e) = std::fs::create_dir_all(&target_cur) {
            self.status_error = Some(format!("{e:#?}"));
            return;
        }

        let mut failed = false;
        for path in &all_paths {
            let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let dest = target_cur.join(crate::core::maildir::sanitize_filename(filename));
            if let Err(e) = std::fs::rename(path, &dest)
                .or_else(|_| std::fs::copy(path, &dest).and_then(|_| std::fs::remove_file(path)))
            {
                self.status_error = Some(format!("{e:#?}"));
                failed = true;
                break;
            }
        }

        if failed {
            // Partial move: let sync reconcile disk vs memory.
            return;
        }

        self.maildirs[self.current_mb].remove(&root_path);
        self.maildirs[self.current_mb].invalidate();
        self.threads[self.current_mb].invalidate();

        let _ = self.maildirs[target_mb_idx].sync();
        self.threads[target_mb_idx].invalidate();
        let n = all_paths.len();
        self.notify(format!(
            "Moved thread ({n} email{}) to {}",
            if n == 1 { "" } else { "s" },
            self.mailboxes[target_mb_idx].label
        ));
    }

    /// Copy `text` to the system clipboard.
    ///
    /// Native clipboard utilities (`wl-copy`, `xclip`, `xsel`) are tried first
    /// because they fork a helper that keeps serving the selection after the
    /// key press, which is far more reliable than `arboard` on Wayland where the
    /// selection is otherwise dropped as soon as ownership changes. `arboard` is
    /// kept as a last-resort fallback.
    fn copy_to_clipboard(&mut self, text: &str) -> anyhow::Result<()> {
        if copy_via_cli(text) {
            return Ok(());
        }
        if let Some(ref mut cb) = self.clipboard {
            cb.set_text(text)?;
            return Ok(());
        }
        anyhow::bail!("no clipboard backend available (install wl-clipboard or xclip)")
    }
}

/// Try the available native clipboard utilities in turn, returning `true` on the
/// first one that accepts the text.
fn copy_via_cli(text: &str) -> bool {
    // Prefer the backend matching the active session, then fall back to the
    // others so it still works under XWayland or a plain X11 session.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["-i", "-b"]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["-i", "-b"]),
            ("wl-copy", &[]),
        ]
    };
    candidates
        .iter()
        .any(|(cmd, args)| spawn_copy(cmd, args, text).is_ok())
}

/// Spawn a clipboard utility and feed `text` to its stdin.
fn spawn_copy(cmd: &str, args: &[&str], text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Closing stdin (dropped at end of this block) signals end of input. These
    // tools fork a background helper and the foreground process then exits, so
    // waiting on it returns promptly and reaps it.
    child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("no stdin"))?
        .write_all(text.as_bytes())?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("clipboard utility failed"))
    }
}

/// Run a shell sync command with a timeout, killing the entire process group
/// on timeout so hung sync processes (e.g. `mbsync`) do not stay alive holding
/// maildir locks.
fn run_sync_command(cmd: &str, timeout: Duration) -> Option<String> {
    use std::process::{Command, Stdio};

    let mut command = Command::new("sh");
    command
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return Some(e.to_string()),
    };

    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr_bytes = stderr_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                if status.success() {
                    return None;
                }
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                let trimmed = stderr.trim();
                let code = status.code().unwrap_or(-1);
                return Some(if trimmed.is_empty() {
                    format!("exit {code}")
                } else {
                    trimmed.to_string()
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    #[cfg(unix)]
                    {
                        let pgid = child.id();
                        let _ = Command::new("sh")
                            .args(["-c", &format!("kill -9 -{pgid}")])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Some(format!(
                        "sync timed out after {} seconds",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Some(e.to_string());
            }
        }
    }
}

/// Format a desktop notification `(summary, body)` for newly arrived emails
/// in the mailbox `label`.
fn format_notification(label: &str, emails: &[Email]) -> (String, String) {
    let mut lines: Vec<String> = emails
        .iter()
        .take(MAX_NOTIFICATION_EMAILS)
        .map(|email| {
            let author = {
                let s = email.from.short().trim();
                if s.is_empty() { "(unknown)" } else { s }
            };
            let trimmed_subject = email.subject.trim();
            let subject = if trimmed_subject.is_empty() {
                "(no subject)".to_string()
            } else {
                utils::truncate_string(trimmed_subject, MAX_NOTIFICATION_SUBJECT_LEN)
            };
            format!("{author}: {subject}")
        })
        .collect();

    if emails.len() > MAX_NOTIFICATION_EMAILS {
        let remaining = emails.len() - MAX_NOTIFICATION_EMAILS;
        lines.push(format!("+{remaining} more"));
    }

    (label.to_string(), lines.join("\n"))
}

/// Returns the first icon name from `candidates` that can be found in common
/// freedesktop icon directories, or the last candidate as a final fallback.
fn resolve_notification_icon(candidates: &[&str]) -> String {
    let search_dirs = [
        "/usr/share/icons/Adwaita",
        "/usr/share/icons/hicolor",
        "/usr/share/icons/gnome",
        "/usr/share/pixmaps",
    ];
    let extensions = ["png", "svg", "xpm"];

    for name in candidates {
        for dir in &search_dirs {
            let base = std::path::Path::new(dir);
            // pixmaps is flat; icon themes have subdirs
            for ext in &extensions {
                if base.join(format!("{name}.{ext}")).exists() {
                    return name.to_string();
                }
            }
            // Walk one level of size dirs (e.g. hicolor/48x48/apps/)
            if let Ok(entries) = std::fs::read_dir(base) {
                for size_dir in entries.flatten() {
                    for subdir in ["apps", "mimetypes", "status"] {
                        for ext in &extensions {
                            if size_dir
                                .path()
                                .join(subdir)
                                .join(format!("{name}.{ext}"))
                                .exists()
                            {
                                return name.to_string();
                            }
                        }
                    }
                }
            }
        }
    }

    // Last candidate is the final fallback (notify-rust shows no icon if missing)
    candidates
        .last()
        .copied()
        .unwrap_or("dialog-information")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn mb(label: &str, path: &str) -> config::Mailbox {
        config::Mailbox {
            label: label.to_string(),
            path: path.to_string(),
            markers: false,
            notifications: false,
        }
    }

    fn make_account(name: &str, mailboxes: Vec<config::Mailbox>) -> config::Account {
        config::Account {
            name: name.to_string(),
            dir: std::path::PathBuf::new(),
            mailboxes,
            smtp: config::Smtp {
                host: String::new(),
                port: 0,
                username: String::new(),
                name: None,
                password: String::new(),
            },
        }
    }

    fn make_config(mailboxes: Vec<config::Mailbox>) -> Config {
        let accounts = if mailboxes.is_empty() {
            Vec::new()
        } else {
            vec![make_account("default", mailboxes)]
        };
        Config {
            sync: None,
            gpg: None,
            status: None,
            ui: None,
            accounts,
        }
    }

    fn make_multi_app(accounts: Vec<config::Account>) -> App {
        let mut mailboxes = Vec::new();
        let mut mb_accounts = Vec::new();
        let mut maildirs = Vec::new();
        let mut threads = Vec::new();
        let mut address_books = Vec::new();

        for (acct_idx, acct) in accounts.iter().enumerate() {
            for mb in &acct.mailboxes {
                let md = Maildir::new(&mb.path).unwrap_or_default();
                let tv = ThreadsView::new(md.threads());
                mailboxes.push(mb.clone());
                mb_accounts.push(acct_idx);
                maildirs.push(md);
                threads.push(tv);
            }
            address_books.push(AddressBook::default());
        }

        let mut sidebar_state = ListState::default();
        sidebar_state.select(draw::sidebar_row_for_mailbox(&accounts, 0));

        let cfg = Config {
            sync: None,
            gpg: None,
            status: None,
            ui: None,
            accounts,
        };

        App {
            sidebar_state,
            sidebar_width: 0,
            config: cfg,
            mailboxes,
            mb_accounts,
            maildirs,
            threads,
            tabs: Vec::new(),
            current_tab: 0,
            current_mb: 0,
            pending_sync: None,
            sync_error: None,
            pending_sends: Vec::new(),
            quit_requested: false,
            quit_confirm: false,
            search: SearchMode::Off,
            sender_search: SearchMode::Off,
            last_search: LastSearch::Subject,
            move_mode: MoveMode::Off,
            send_mode: SendMode::Off,
            help: None,
            status_error: None,
            toast: None,
            hit: HitAreas::default(),
            show_preview: false,
            focus: Pane::List,
            preview: None,
            terminal: None,
            address_books,
            clipboard: Clipboard::new().ok(),
        }
    }

    fn make_app(mailboxes: Vec<config::Mailbox>) -> App {
        let cfg = make_config(mailboxes);
        make_multi_app(cfg.accounts)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn push_tab(app: &mut App, subject: &str) {
        app.tabs
            .push(Tab::Email(Box::new(EmailView::new_stub(subject)), 0));
        app.current_tab = app.tabs.len();
    }

    fn make_threads(ids: &[&str]) -> crate::core::thread::EmailThreadList {
        use crate::core::thread::{Email, EmailThread, EmailThreadList};
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;
        EmailThreadList::new(RefCell::new(
            ids.iter()
                .map(|id| {
                    Rc::new(EmailThread {
                        parent: Email::new(
                            id,
                            None,
                            "",
                            "",
                            None,
                            PathBuf::from(format!("/mb/new/{}", id)),
                        ),
                        replies: RefCell::new(Vec::new()),
                    })
                })
                .collect(),
        ))
    }

    // ── main view ────────────────────────────────────────────────────────────

    #[test]
    fn status_error_dismissed_by_esc() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.status_error = Some("connection error".to_string());
        assert!(app.handle_key(key(KeyCode::Esc)));
        assert!(app.status_error.is_none());
    }

    #[test]
    fn status_error_dismissed_by_enter() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.status_error = Some("connection error".to_string());
        assert!(app.handle_key(key(KeyCode::Enter)));
        assert!(app.status_error.is_none());
    }

    #[test]
    fn status_error_dismissed_by_any_key_without_side_effects() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.status_error = Some("connection error".to_string());
        // Pressing 'C' dismisses the modal error without opening a compose tab.
        assert!(app.handle_key(key(KeyCode::Char('C'))));
        assert!(app.status_error.is_none());
        assert!(app.tabs.is_empty());
        // Pressing 'C' a second time now opens the compose tab.
        assert!(app.handle_key(key(KeyCode::Char('C'))));
        assert_eq!(app.tabs.len(), 1);
        assert!(matches!(app.tabs[0], Tab::Compose(_, _, 0)));
    }

    #[test]
    fn status_error_dismissed_by_q_without_quitting() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.status_error = Some("connection error".to_string());
        assert!(app.handle_key(key(KeyCode::Char('Q'))));
        assert!(app.status_error.is_none());
        assert!(!app.handle_key(key(KeyCode::Char('Q'))));
    }

    #[test]
    fn run_sync_command_kills_timed_out_child_process_group() {
        let dir = make_maildir_dir();
        let marker = dir.join("leaked");
        // Spawn a subshell/child that would create `marker` after 500ms if not killed.
        let cmd = format!(
            "sh -c 'sleep 0.5; touch {}' & wait",
            marker.to_str().unwrap()
        );
        let res = run_sync_command(&cmd, Duration::from_millis(100));
        assert!(
            res.as_deref()
                .is_some_and(|s| s.starts_with("sync timed out")),
            "got: {res:?}"
        );
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            !marker.exists(),
            "timed-out sync child process was not killed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_failure_allows_subsequent_sync_and_manual_upgrade() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.config.sync = Some(config::Sync {
            command: "echo 'network unreachable' >&2; exit 1".to_string(),
            interval: 60,
            timeout: None,
        });

        // Background sync fails -> sets sync_error, not status_error.
        app.trigger_sync(false);
        while !app.poll_sync() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.status_error.is_none());
        assert_eq!(app.sync_error.as_deref(), Some("sync: network unreachable"));

        // Background sync upgraded to manual via Ctrl+S while in flight sets status_error.
        let (tx, rx) = mpsc::channel();
        app.pending_sync = Some(PendingSync {
            rx,
            is_manual: false,
        });
        app.handle_key(ctrl(KeyCode::Char('s')));
        assert!(app.pending_sync.as_ref().unwrap().is_manual);
        tx.send(Some("offline".to_string())).unwrap();
        assert!(app.poll_sync());
        assert_eq!(app.status_error.as_deref(), Some("sync: offline"));
        app.status_error = None;

        // Subsequent sync succeeds once connection recovers -> clears sync_error.
        app.config.sync = Some(config::Sync {
            command: "true".to_string(),
            interval: 60,
            timeout: None,
        });
        app.trigger_sync(true);
        while !app.poll_sync() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.sync_error.is_none());
        assert!(app.status_error.is_none());
    }

    #[test]
    fn capital_q_in_main_quits() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert!(!app.handle_key(key(KeyCode::Char('Q'))));
    }

    #[test]
    fn lowercase_q_in_main_does_not_quit() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert!(app.handle_key(key(KeyCode::Char('q'))));
    }

    #[test]
    fn capital_j_moves_current_mb_down() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")]);
        app.handle_key(key(KeyCode::Char('J')));
        assert_eq!(app.mailboxes[app.current_mb].label, "Sent");
        assert_eq!(app.current_mb, 1);
    }

    #[test]
    fn capital_k_moves_current_mb_up() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")]);
        app.handle_key(key(KeyCode::Char('J')));
        app.handle_key(key(KeyCode::Char('K')));
        assert_eq!(app.mailboxes[app.current_mb].label, "Inbox");
        assert_eq!(app.current_mb, 0);
    }

    #[test]
    fn capital_j_clamped_at_last_mailbox() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('J')));
        app.handle_key(key(KeyCode::Char('J')));
        assert_eq!(app.current_mb, 0);
    }

    #[test]
    fn capital_k_clamped_at_first_mailbox() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")]);
        app.handle_key(key(KeyCode::Char('K')));
        assert_eq!(app.current_mb, 0);
    }

    #[test]
    fn j_moves_thread_down() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn k_moves_thread_up() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn down_moves_thread_down() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn up_moves_thread_up() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "a");
    }

    // ── g/G first/last email ────────────────────────────────────────────────

    #[test]
    fn g_moves_to_first_email() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b", "c"]));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j'))); // select "c"
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "a");
    }

    #[test]
    fn g_on_empty_threads_does_not_panic() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&[]));
        app.handle_key(key(KeyCode::Char('g')));
        assert!(app.threads[0].selected().is_none());
    }

    #[test]
    fn capital_g_moves_to_last_email() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b", "c"]));
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "c");
    }

    #[test]
    fn capital_g_on_empty_threads_does_not_panic() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&[]));
        app.handle_key(key(KeyCode::Char('G')));
        assert!(app.threads[0].selected().is_none());
    }

    // ── J/K in email tab ─────────────────────────────────────────────────────

    #[test]
    fn capital_j_in_email_tab_moves_thread_down() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        push_tab(&mut app, "current");
        app.handle_key(key(KeyCode::Char('J')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "b");
    }

    #[test]
    fn capital_k_in_email_tab_moves_thread_up() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b"]));
        // start on "b"
        if let Some(tv) = app.threads.get_mut(0) {
            tv.next_email(1);
        }
        push_tab(&mut app, "current");
        app.handle_key(key(KeyCode::Char('K')));
        assert_eq!(app.threads[0].selected().unwrap().parent.message_id, "a");
    }

    // ── open_selected_email ──────────────────────────────────────────────────

    #[test]
    fn enter_on_already_open_email_switches_to_existing_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);

        // Push a stub tab whose message_id is "stub@test"
        push_tab(&mut app, "Subject");
        let initial_tab_count = app.tabs.len();

        // Set up a thread with the same message_id as the stub
        app.threads[0] = ThreadsView::new(make_threads(&["stub@test"]));
        app.current_tab = 0; // back to Kingi

        app.handle_key(key(KeyCode::Enter));

        // No new tab should have been opened
        assert_eq!(app.tabs.len(), initial_tab_count);
        // current_tab should switch to the existing tab (index 1)
        assert_eq!(app.current_tab, 1);
    }

    // ── tab view ─────────────────────────────────────────────────────────────

    #[test]
    fn kingi_tab_cannot_be_closed() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert_eq!(app.current_tab, 0);
        app.close_current_tab();
        assert_eq!(app.current_tab, 0);
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn close_only_tab_returns_to_kingi() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.tabs.is_empty());
        assert_eq!(app.current_tab, 0);
    }

    #[test]
    fn close_middle_tab_moves_to_next() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        push_tab(&mut app, "B");
        push_tab(&mut app, "C");
        app.current_tab = 2; // on B
        app.close_current_tab();
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.current_tab, 2); // now pointing at C
    }

    #[test]
    fn close_last_tab_moves_to_previous() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        push_tab(&mut app, "B");
        app.current_tab = 2; // on B (last)
        app.close_current_tab();
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.current_tab, 1); // moved to A
    }

    #[test]
    fn q_in_email_tab_returns_true() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "Subject A");
        assert!(app.handle_key(key(KeyCode::Char('q'))));
    }

    #[test]
    fn ctrl_n_cycles_tabs_from_any_view() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        app.current_tab = 0; // on Kingi
        app.handle_key(ctrl(KeyCode::Char('n')));
        assert_eq!(app.current_tab, 1); // moved to email tab
        app.handle_key(ctrl(KeyCode::Char('n')));
        assert_eq!(app.current_tab, 0); // wrapped back to Kingi
    }

    #[test]
    fn ctrl_n_from_kingi_moves_to_first_email_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        app.current_tab = 0;
        app.handle_key(ctrl(KeyCode::Char('n')));
        assert_eq!(app.current_tab, 1);
    }

    #[test]
    fn ctrl_n_wraps_from_last_tab_to_kingi() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        push_tab(&mut app, "B");
        app.current_tab = 2;
        app.handle_key(ctrl(KeyCode::Char('n')));
        assert_eq!(app.current_tab, 0);
    }

    #[test]
    fn ctrl_p_from_kingi_wraps_to_last_email_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        push_tab(&mut app, "B");
        app.current_tab = 0;
        app.handle_key(ctrl(KeyCode::Char('p')));
        assert_eq!(app.current_tab, 2);
    }

    #[test]
    fn ctrl_p_moves_to_prev_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        push_tab(&mut app, "B");
        app.current_tab = 2;
        app.handle_key(ctrl(KeyCode::Char('p')));
        assert_eq!(app.current_tab, 1);
    }

    // ── draw ─────────────────────────────────────────────────────────────────

    #[test]
    fn draw_kingi_tab_always_present() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw::draw(frame, &mut app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let first_row: String = (0..buf.area().width)
            .map(|x| buf.cell((x, 0)).map_or(" ", |c| c.symbol()))
            .collect();
        assert!(first_row.contains("Kingi"), "got: {first_row}");
    }

    #[test]
    fn draw_email_tab_subject_in_tab_bar() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "Hello subject");
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw::draw(frame, &mut app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let first_row: String = (0..buf.area().width)
            .map(|x| buf.cell((x, 0)).map_or(" ", |c| c.symbol()))
            .collect();
        assert!(first_row.contains("Hello subject"), "got: {first_row}");
    }

    // ── delete ────────────────────────────────────────────────────────────────

    #[test]
    fn capital_d_in_main_with_no_threads_is_noop() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert!(app.handle_key(key(KeyCode::Char('D'))));
    }

    #[test]
    fn capital_d_in_email_tab_closes_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        assert_eq!(app.tabs.len(), 1);
        app.handle_key(key(KeyCode::Char('D')));
        assert!(app.tabs.is_empty());
        assert_eq!(app.current_tab, 0);
    }

    #[test]
    fn capital_d_in_email_tab_returns_true() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "A");
        assert!(app.handle_key(key(KeyCode::Char('D'))));
    }

    // ── sidebar ──────────────────────────────────────────────────────────────

    fn rendered_sidebar_lines(
        state: &mut ListState,
        mailboxes: &[config::Mailbox],
        maildirs: &[Maildir],
        w: u16,
        h: u16,
    ) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};
        let accounts = vec![make_account("default", mailboxes.to_vec())];
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let unread: Vec<usize> = maildirs.iter().map(Maildir::unread_count).collect();
                let items = draw::sidebar_items(&accounts, &unread, &[]);
                draw::draw_sidebar(frame, ratatui::layout::Rect::new(0, 0, w, h), state, items);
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

    #[test]
    fn new_empty_mailboxes_has_no_sidebar_selection() {
        let app = make_app(vec![]);
        assert!(app.sidebar_state.selected().is_none());
    }

    #[test]
    fn new_nonempty_mailboxes_selects_first_in_sidebar() {
        let app = make_app(vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")]);
        // Row 0 is the account header; row 1 is the first mailbox.
        assert_eq!(app.sidebar_state.selected(), Some(1));
        assert_eq!(app.current_mb, 0);
    }

    #[test]
    fn draw_sidebar_shows_mailbox_title() {
        let mut state = ListState::default();
        state.select(Some(1));
        let mailboxes = vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")];
        let lines = rendered_sidebar_lines(&mut state, &mailboxes, &[], 30, 6);
        let content: String = lines.join("\n");
        assert!(content.contains("default"), "got:\n{}", content);
        assert!(content.contains("Inbox"), "got:\n{}", content);
    }

    #[test]
    fn draw_sidebar_renders_all_labels() {
        let mut state = ListState::default();
        state.select(Some(1));
        let mailboxes = vec![
            mb("Inbox", "/inbox"),
            mb("Sent", "/sent"),
            mb("Drafts", "/drafts"),
        ];
        let lines = rendered_sidebar_lines(&mut state, &mailboxes, &[], 30, 6);
        let content: String = lines.join("\n");
        assert!(content.contains("Inbox"), "got:\n{}", content);
        assert!(content.contains("Sent"), "got:\n{}", content);
        assert!(content.contains("Drafts"), "got:\n{}", content);
    }

    #[test]
    fn draw_sidebar_shows_unread_count() {
        use crate::core::maildir::Maildir;

        let mut state = ListState::default();
        state.select(Some(1));
        let mailboxes = vec![mb("Inbox", "/mail/inbox")];
        // Maildir with unread emails will show count
        let maildirs = vec![Maildir::default()];
        let lines = rendered_sidebar_lines(&mut state, &mailboxes, &maildirs, 30, 6);
        let content: String = lines.join("\n");
        // Default Maildir has no unread, so just label shown
        assert!(content.contains("Inbox"), "got:\n{}", content);
    }

    #[test]
    fn sidebar_state_syncs_with_current_mb_on_draw() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Sent", "/sent")]);
        app.current_mb = 1;
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw::draw_main(frame, frame.area(), &mut app))
            .unwrap();
        // Row 0 = header, row 1 = Inbox (mb 0), row 2 = Sent (mb 1)
        assert_eq!(app.sidebar_state.selected(), Some(2));
    }

    #[test]
    fn multi_account_sidebar_skips_headers_and_scopes_move_and_trash() {
        use ratatui::{Terminal, backend::TestBackend};
        let acct0_inbox = make_maildir_dir();
        let acct0_trash = make_maildir_dir();
        let acct1_inbox = make_maildir_dir();
        let acct1_sent = make_maildir_dir();
        let acct1_trash = make_maildir_dir();

        let src_path = write_test_email(&acct1_inbox, "msg1:2,S");

        let acct0 = make_account(
            "personal",
            vec![
                mb("Inbox", acct0_inbox.to_str().unwrap()),
                mb("Trash", acct0_trash.to_str().unwrap()),
            ],
        );
        let acct1 = make_account(
            "work",
            vec![
                mb("Inbox", acct1_inbox.to_str().unwrap()),
                mb("Sent", acct1_sent.to_str().unwrap()),
                mb("Trash", acct1_trash.to_str().unwrap()),
            ],
        );
        let mut app = make_multi_app(vec![acct0, acct1]);

        // Step across accounts with J: 0 (personal/Inbox) -> 1 (personal/Trash) -> 2 (work/Inbox)
        app.handle_key(key(KeyCode::Char('J')));
        app.handle_key(key(KeyCode::Char('J')));
        assert_eq!(app.current_mb, 2);
        assert_eq!(app.current_account_idx(), 1);

        // Sidebar visual row for work/Inbox:
        // 0: personal, 1: Inbox, 2: Trash, 3: "", 4: work, 5: Inbox
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw::draw_main(frame, frame.area(), &mut app))
            .unwrap();
        assert_eq!(app.sidebar_state.selected(), Some(5));

        // Move targets for work/Inbox only include work's non-Drafts mailboxes (Sent, Trash)
        let targets: Vec<_> = app.move_targets().map(|(_, m)| m.label.as_str()).collect();
        assert_eq!(targets, vec!["Sent", "Trash"]);

        // Deleting in work/Inbox moves to work/Trash, not personal/Trash
        app.delete_selected_thread();
        assert!(!src_path.exists());
        assert!(acct1_trash.join("cur").join("msg1:2,S").exists());
        assert!(!acct0_trash.join("cur").join("msg1:2,S").exists());

        let _ = std::fs::remove_dir_all(&acct0_inbox);
        let _ = std::fs::remove_dir_all(&acct0_trash);
        let _ = std::fs::remove_dir_all(&acct1_inbox);
        let _ = std::fs::remove_dir_all(&acct1_sent);
        let _ = std::fs::remove_dir_all(&acct1_trash);
    }

    // ── search ───────────────────────────────────────────────────────────────

    #[test]
    fn slash_enters_search_mode() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('/')));
        assert!(matches!(app.search, SearchMode::Typing(_)));
    }

    #[test]
    fn search_esc_clears_and_exits() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('i')));
        assert!(matches!(app.search, SearchMode::Typing(ref s) if s == "hi"));
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.search, SearchMode::Off));
        assert!(app.threads[0].search().is_none());
    }

    #[test]
    fn search_enter_keeps_filter() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('t')));
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.search, SearchMode::Applied));
        assert_eq!(app.threads[0].search(), Some("t"));
    }

    #[test]
    fn search_slash_again_prefills_previous_query() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.search, SearchMode::Applied));

        app.handle_key(key(KeyCode::Char('/')));
        assert!(matches!(app.search, SearchMode::Typing(ref s) if s == "hi"));
    }

    #[test]
    fn search_esc_from_applied_clears_filter() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.search, SearchMode::Applied));
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.search, SearchMode::Off));
        assert!(app.threads[0].search().is_none());
    }

    // ── move ─────────────────────────────────────────────────────────────────

    use std::sync::atomic::{AtomicU64, Ordering};

    static MOVE_TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn make_maildir_dir() -> std::path::PathBuf {
        let id = MOVE_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kingi-app-move-test-{}-{}", std::process::id(), id));
        std::fs::create_dir_all(dir.join("new")).unwrap();
        std::fs::create_dir_all(dir.join("cur")).unwrap();
        dir
    }

    fn make_app_with_dirs(dirs: &[&std::path::Path]) -> App {
        let labels: Vec<String> = (0..dirs.len()).map(|i| format!("MB{i}")).collect();
        make_app_with_labeled_dirs(&labels, dirs)
    }

    fn make_app_with_labeled_dirs(labels: &[String], dirs: &[&std::path::Path]) -> App {
        let mailboxes: Vec<config::Mailbox> = labels
            .iter()
            .zip(dirs.iter())
            .map(|(label, d)| config::Mailbox {
                label: label.clone(),
                path: d.to_str().unwrap().to_string(),
                markers: false,
                notifications: false,
            })
            .collect();
        make_app(mailboxes)
    }

    fn write_test_email(dir: &std::path::Path, filename: &str) -> std::path::PathBuf {
        let path = dir.join("cur").join(filename);
        let content = format!(
            "Message-ID: <{filename}>\r\n\
             From: Test <test@example.com>\r\n\
             Subject: Test\r\n\
             Date: Mon, 01 Jan 2024 00:00:00 +0000\r\n\
             \r\n\
             Body\r\n"
        );
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn save_and_reopen_draft_keeps_attachments_and_failures_keep_editor() {
        let dir = make_maildir_dir();
        let file = dir.join("document.pdf");
        std::fs::write(&file, [0, 1, 255]).unwrap();
        let mut app = make_app_with_labeled_dirs(&["Drafts".to_string()], &[&dir]);
        app.config.accounts[0].smtp.username = "me@x.com".to_string();
        let mut editor = Editor::new("To: \nSubject: File\n--- body ---\nBody");
        editor
            .attachments
            .push(crate::core::attachment::Attachment::from_file(&file).unwrap());
        std::fs::remove_file(&file).unwrap();
        app.tabs
            .push(Tab::Compose(Box::new(editor), ComposeKind::New, 0));
        app.current_tab = 1;
        // No recipients: message building fails before SMTP is contacted.
        app.execute_send_action(&SendAction::Send);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.status_error.is_some());
        app.status_error = None;
        app.execute_send_action(&SendAction::SaveDraft);
        assert!(app.tabs.is_empty());
        assert_eq!(app.maildirs[0].email_count(), 1);
        app.open_selected_email();
        let Some(Tab::Compose(ed, _, 0)) = app.tabs.first() else {
            panic!("draft not reopened")
        };
        assert_eq!(ed.attachments[0].name, "document.pdf");
        assert_eq!(ed.attachments[0].data, [0, 1, 255]);
        assert!(ed.text().contains("Body"));
        // A save failure also leaves the complete editor available.
        app.config.accounts[0].smtp.username.clear();
        app.execute_send_action(&SendAction::SaveDraft);
        assert_eq!(app.tabs.len(), 1);
        assert!(app.status_error.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn move_email_removes_source_file() {
        let src = make_maildir_dir();
        let dst = make_maildir_dir();
        let src_path = write_test_email(&src, "msg1:2,S");

        let mut app = make_app_with_dirs(&[&src, &dst]);
        assert!(src_path.exists());
        app.move_selected_email(1);

        assert!(!src_path.exists(), "source file must be removed after move");
        assert!(
            dst.join("cur").join("msg1:2,S").exists(),
            "file must appear in destination cur/"
        );

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn move_email_updates_in_memory_state() {
        let src = make_maildir_dir();
        let dst = make_maildir_dir();
        write_test_email(&src, "msg1:2,S");

        let mut app = make_app_with_dirs(&[&src, &dst]);
        assert_eq!(app.maildirs[0].email_count(), 1);
        assert_eq!(app.maildirs[1].email_count(), 0);

        app.move_selected_email(1);

        assert_eq!(app.maildirs[0].email_count(), 0);
        assert_eq!(app.maildirs[1].email_count(), 1);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    // ── trash ────────────────────────────────────────────────────────────────

    #[test]
    fn delete_moves_to_trash_when_configured() {
        let inbox = make_maildir_dir();
        let trash = make_maildir_dir();
        let src_path = write_test_email(&inbox, "msg1:2,S");

        let labels = vec!["Inbox".to_string(), "Trash".to_string()];
        let mut app = make_app_with_labeled_dirs(&labels, &[&inbox, &trash]);
        assert!(src_path.exists());

        app.delete_selected_thread();

        assert!(!src_path.exists(), "source file must be removed from inbox");
        assert!(
            trash.join("cur").join("msg1:2,S").exists(),
            "file must appear in trash cur/"
        );
        assert_eq!(app.maildirs[0].email_count(), 0);
        assert_eq!(app.maildirs[1].email_count(), 1);

        let _ = std::fs::remove_dir_all(&inbox);
        let _ = std::fs::remove_dir_all(&trash);
    }

    #[test]
    fn delete_in_trash_permanently_removes() {
        let inbox = make_maildir_dir();
        let trash = make_maildir_dir();
        let trash_path = write_test_email(&trash, "msg1:2,S");

        let labels = vec!["Inbox".to_string(), "Trash".to_string()];
        let mut app = make_app_with_labeled_dirs(&labels, &[&inbox, &trash]);
        app.current_mb = 1;
        app.sidebar_state.select(Some(1));

        app.delete_selected_thread();

        assert!(!trash_path.exists(), "file must be permanently deleted");
        assert_eq!(app.maildirs[1].email_count(), 0);

        let _ = std::fs::remove_dir_all(&inbox);
        let _ = std::fs::remove_dir_all(&trash);
    }

    #[test]
    fn delete_without_trash_permanently_removes() {
        let inbox = make_maildir_dir();
        let src_path = write_test_email(&inbox, "msg1:2,S");

        let mut app = make_app_with_dirs(&[&inbox]);
        assert!(src_path.exists());

        app.delete_selected_thread();

        assert!(!src_path.exists(), "file must be permanently deleted");
        assert_eq!(app.maildirs[0].email_count(), 0);

        let _ = std::fs::remove_dir_all(&inbox);
    }

    // ── move thread ─────────────────────────────────────────────────────

    fn write_test_reply(
        dir: &std::path::Path,
        filename: &str,
        reply_to: &str,
    ) -> std::path::PathBuf {
        let path = dir.join("cur").join(filename);
        let content = format!(
            "Message-ID: <{filename}>\r\n\
             In-Reply-To: <{reply_to}>\r\n\
             From: Test <test@example.com>\r\n\
             Subject: Re: Test\r\n\
             Date: Tue, 02 Jan 2024 00:00:00 +0000\r\n\
             \r\n\
             Reply body\r\n"
        );
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn move_thread_moves_all_files() {
        let src = make_maildir_dir();
        let dst = make_maildir_dir();
        let parent_path = write_test_email(&src, "parent:2,S");
        let child_path = write_test_reply(&src, "child:2,S", "parent:2,S");

        let mut app = make_app_with_dirs(&[&src, &dst]);
        assert_eq!(app.maildirs[0].email_count(), 2);

        app.move_selected_thread(1);

        assert!(!parent_path.exists(), "parent must be removed from source");
        assert!(!child_path.exists(), "child must be removed from source");
        assert!(
            dst.join("cur").join("parent:2,S").exists(),
            "parent must appear in target cur/"
        );
        assert!(
            dst.join("cur").join("child:2,S").exists(),
            "child must appear in target cur/"
        );

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn move_thread_updates_in_memory_state() {
        let src = make_maildir_dir();
        let dst = make_maildir_dir();
        write_test_email(&src, "parent:2,S");
        write_test_reply(&src, "child:2,S", "parent:2,S");

        let mut app = make_app_with_dirs(&[&src, &dst]);
        assert_eq!(app.maildirs[0].email_count(), 2);
        assert_eq!(app.maildirs[1].email_count(), 0);

        app.move_selected_thread(1);

        assert_eq!(app.maildirs[0].email_count(), 0);
        assert_eq!(app.maildirs[1].email_count(), 2);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    // ── mark all read ────────────────────────────────────────────────────────

    fn write_unread_email(dir: &std::path::Path, filename: &str) {
        let path = dir.join("new").join(filename);
        let content = format!(
            "Message-ID: <{filename}>\r\n\
             From: Test <test@example.com>\r\n\
             Subject: Test\r\n\
             Date: Mon, 01 Jan 2024 00:00:00 +0000\r\n\
             \r\n\
             Body\r\n"
        );
        std::fs::write(&path, content).unwrap();
    }

    #[test]
    fn ctrl_a_marks_all_as_read() {
        let dir = make_maildir_dir();
        write_unread_email(&dir, "msg1");
        write_unread_email(&dir, "msg2");
        write_test_email(&dir, "msg3:2,S");

        let mut app = make_app_with_dirs(&[&dir]);
        assert_eq!(app.maildirs[0].email_count(), 3);

        app.handle_key(ctrl(KeyCode::Char('a')));

        // Unread files should have moved from new/ to cur/ with S flag
        assert!(!dir.join("new").join("msg1").exists());
        assert!(!dir.join("new").join("msg2").exists());
        assert!(dir.join("cur").join("msg1:2,S").exists());
        assert!(dir.join("cur").join("msg2:2,S").exists());
        // Already-read email unchanged
        assert!(dir.join("cur").join("msg3:2,S").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── notifications ────────────────────────────────────────────────────────

    fn make_notif_email(id: &str, name: &str, addr: &str, subject: &str) -> Email {
        let mut email = Email::new(
            id,
            None,
            name,
            subject,
            None,
            std::path::PathBuf::from(format!("/mb/new/{id}")),
        );
        email.from = Address::new(name, addr);
        email
    }

    #[test]
    fn format_notification_single_email_with_name_and_subject() {
        let emails = vec![make_notif_email(
            "1@test",
            "Alice",
            "alice@example.com",
            "Hello world",
        )];
        let (summary, body) = format_notification("Inbox", &emails);
        assert_eq!(summary, "Inbox");
        assert_eq!(body, "Alice: Hello world");
    }

    #[test]
    fn format_notification_falls_back_to_address_when_no_name() {
        let emails = vec![make_notif_email(
            "1@test",
            "",
            "bob@example.com",
            "Patch review",
        )];
        let (summary, body) = format_notification("LKML", &emails);
        assert_eq!(summary, "LKML");
        assert_eq!(body, "bob@example.com: Patch review");
    }

    #[test]
    fn format_notification_empty_subject_uses_placeholder() {
        let emails = vec![make_notif_email("1@test", "Alice", "a@x.com", "   ")];
        let (_, body) = format_notification("Inbox", &emails);
        assert_eq!(body, "Alice: (no subject)");
    }

    #[test]
    fn format_notification_truncates_long_subject() {
        let long_subject =
            "This is a very long email subject line that exceeds forty characters easily";
        let emails = vec![make_notif_email("1@test", "Alice", "a@x.com", long_subject)];
        let (_, body) = format_notification("Inbox", &emails);
        let expected_subj = utils::truncate_string(long_subject, MAX_NOTIFICATION_SUBJECT_LEN);
        assert!(expected_subj.ends_with('…'));
        assert_eq!(body, format!("Alice: {expected_subj}"));
    }

    #[test]
    fn format_notification_multiple_emails_up_to_limit() {
        let emails = vec![
            make_notif_email("1@test", "Alice", "a@x.com", "First subject"),
            make_notif_email("2@test", "Bob", "b@x.com", "Second subject"),
            make_notif_email("3@test", "Carol", "c@x.com", "Third subject"),
        ];
        let (summary, body) = format_notification("Inbox", &emails);
        assert_eq!(summary, "Inbox");
        assert_eq!(
            body,
            "Alice: First subject\nBob: Second subject\nCarol: Third subject"
        );
    }

    #[test]
    fn format_notification_overflow_appends_more_count() {
        let emails: Vec<Email> = (1..=8)
            .map(|i| {
                make_notif_email(
                    &format!("{i}@test"),
                    &format!("User{i}"),
                    "u@x.com",
                    &format!("Subj {i}"),
                )
            })
            .collect();
        let (summary, body) = format_notification("Inbox", &emails);
        assert_eq!(summary, "Inbox");
        assert_eq!(
            body,
            "User1: Subj 1\n\
             User2: Subj 2\n\
             User3: Subj 3\n\
             User4: Subj 4\n\
             User5: Subj 5\n\
             +3 more"
        );
    }

    // ── status bar ───────────────────────────────────────────────────────────

    fn render_screen(app: &mut App, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| draw::draw(frame, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect()
            })
            .collect()
    }

    fn status_line(app: &mut App) -> String {
        render_screen(app, 100, 10).pop().unwrap()
    }

    #[test]
    fn status_bar_shows_normal_mode() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        let line = status_line(&mut app);
        assert!(line.starts_with(" NORMAL "), "got: {line:?}");
        assert!(line.trim_end().ends_with("? help"), "got: {line:?}");
    }

    #[test]
    fn panes_have_titles_with_mailbox_and_position() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b", "c"]));
        app.threads[0].next_email(1);
        let title = render_screen(&mut app, 100, 10).swap_remove(1);
        assert!(title.contains("Mailboxes"), "got: {title:?}");
        assert!(title.contains("┬"), "got: {title:?}");
        assert!(title.contains(" Inbox "), "got: {title:?}");
        assert!(title.trim_end().ends_with("2/3"), "got: {title:?}");
        // The status bar no longer repeats them.
        let line = status_line(&mut app);
        assert!(
            !line.contains("Inbox") && !line.contains("2/3"),
            "got: {line:?}"
        );
    }

    #[test]
    fn status_bar_shows_search_input() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.search = SearchMode::Typing("foo".to_string());
        let line = status_line(&mut app);
        assert!(line.starts_with(" SEARCH "), "got: {line:?}");
        assert!(line.contains("/foo"), "got: {line:?}");
    }

    #[test]
    fn status_bar_shows_read_mode_on_email_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "Hello");
        let line = status_line(&mut app);
        assert!(line.starts_with(" READ "), "got: {line:?}");
        assert!(!line.contains("Inbox"), "got: {line:?}");
    }

    #[test]
    fn status_bar_shows_filters() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b", "c"]));
        app.threads[0].toggle_unread();
        app.threads[0].next_email(1);
        let line = status_line(&mut app);
        assert!(line.contains("NORMAL  unread"), "got: {line:?}");
    }

    #[test]
    fn status_bar_shows_sync_error() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.sync_error = Some("sync: offline".to_string());
        let line = status_line(&mut app);
        assert!(line.contains("✘ sync: offline"), "got: {line:?}");
    }

    // ── tab bar ──────────────────────────────────────────────────────────────

    #[test]
    fn tab_bar_shows_icons_without_separator_line() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "Hello");
        let screen = render_screen(&mut app, 100, 10);
        assert!(screen[0].contains("≡ Kingi"), "got: {:?}", screen[0]);
        assert!(screen[0].contains("✉ Hello"), "got: {:?}", screen[0]);
        assert!(!screen[1].starts_with("────"), "got: {:?}", screen[1]);
    }

    #[test]
    fn tab_bar_marks_modified_compose_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        let ed = Editor::new("To: a@x.com\nSubject: Draft\n--- body ---\nBody");
        app.tabs
            .push(Tab::Compose(Box::new(ed), ComposeKind::New, 0));
        app.current_tab = 1;
        let screen = render_screen(&mut app, 100, 10);
        assert!(screen[0].contains("✎ Draft"), "got: {:?}", screen[0]);
        assert!(!screen[0].contains('●'), "got: {:?}", screen[0]);

        if let Some(Tab::Compose(ed, _, _)) = app.tabs.get_mut(0) {
            ed.on_key(key(KeyCode::Char('x')));
        }
        let screen = render_screen(&mut app, 100, 10);
        assert!(screen[0].contains("✎ Draft ●"), "got: {:?}", screen[0]);
    }

    // ── toasts ───────────────────────────────────────────────────────────────

    #[test]
    fn move_email_shows_toast() {
        let src = make_maildir_dir();
        let dst = make_maildir_dir();
        write_test_email(&src, "msg1:2,S");
        let labels = ["Inbox".to_string(), "Archive".to_string()];
        let mut app = make_app_with_labeled_dirs(&labels, &[&src, &dst]);
        app.move_selected_email(1);
        assert_eq!(app.toast.as_ref().unwrap().message, "Moved to Archive");
        let screen = render_screen(&mut app, 100, 10);
        assert!(
            screen[8].trim_end().ends_with("✔ Moved to Archive"),
            "got: {:?}",
            screen[8]
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn toast_expires_and_bounds_poll_timeout() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert_eq!(app.poll_timeout(), Duration::from_secs(POLLING_TIME));
        app.notify("hello");
        assert!(app.poll_timeout() <= TOAST_DURATION);
        app.expire_toast();
        assert!(app.toast.is_some());
        app.toast.as_mut().unwrap().expires = Instant::now();
        app.expire_toast();
        assert!(app.toast.is_none());
    }

    // ── move popup filter ────────────────────────────────────────────────────

    #[test]
    fn filter_labels_is_case_insensitive_substring() {
        let labels: Vec<String> = ["Archive", "Trash", "Lists/LKML"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(filter_labels(&labels, None), [0, 1, 2]);
        assert_eq!(filter_labels(&labels, Some("")), [0, 1, 2]);
        assert_eq!(filter_labels(&labels, Some("ar")), [0]);
        assert_eq!(filter_labels(&labels, Some("lkml")), [2]);
        assert!(filter_labels(&labels, Some("zzz")).is_empty());
    }

    fn move_filter(app: &App) -> Option<String> {
        match &app.move_mode {
            MoveMode::Active { filter, .. } => filter.clone(),
            MoveMode::Off => None,
        }
    }

    #[test]
    fn move_popup_filters_and_moves_to_match() {
        let dirs: Vec<_> = (0..3).map(|_| make_maildir_dir()).collect();
        write_test_email(&dirs[0], "msg1:2,S");
        let labels = ["Inbox", "Archive", "Junk"].map(String::from);
        let refs: Vec<&std::path::Path> = dirs.iter().map(|d| d.as_path()).collect();
        let mut app = make_app_with_labeled_dirs(&labels, &refs);

        app.handle_key(key(KeyCode::Char('m')));
        // j/k navigate until '/' starts filtering, then they are typed.
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(move_filter(&app).as_deref(), Some("j"));
        let screen = render_screen(&mut app, 100, 12).join("\n");
        assert!(screen.contains("Move to /j_"), "got:\n{screen}");
        // Only the sidebar entry remains; the popup hides non-matches.
        assert_eq!(screen.matches("Archive").count(), 1, "got:\n{screen}");

        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.move_mode, MoveMode::Off));
        assert!(dirs[2].join("cur").join("msg1:2,S").exists());
        for d in &dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn move_popup_esc_clears_filter_then_closes() {
        let dirs: Vec<_> = (0..2).map(|_| make_maildir_dir()).collect();
        write_test_email(&dirs[0], "msg1:2,S");
        let refs: Vec<&std::path::Path> = dirs.iter().map(|d| d.as_path()).collect();
        let mut app = make_app_with_dirs(&refs);
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(move_filter(&app).as_deref(), Some(""));
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(
            app.move_mode,
            MoveMode::Active { filter: None, .. }
        ));
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.move_mode, MoveMode::Off));
        for d in &dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn move_popup_shows_no_matches() {
        let dirs: Vec<_> = (0..2).map(|_| make_maildir_dir()).collect();
        write_test_email(&dirs[0], "msg1:2,S");
        let refs: Vec<&std::path::Path> = dirs.iter().map(|d| d.as_path()).collect();
        let mut app = make_app_with_dirs(&refs);
        app.handle_key(key(KeyCode::Char('m')));
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('z')));
        let screen = render_screen(&mut app, 100, 12).join("\n");
        assert!(screen.contains("No matches"), "got:\n{screen}");
        // Enter with no match closes the popup without moving.
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.move_mode, MoveMode::Off));
        for d in &dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    // ── mouse ────────────────────────────────────────────────────────────────

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click(column: u16, row: u16) -> MouseEvent {
        mouse(MouseEventKind::Down(MouseButton::Left), column, row)
    }

    #[test]
    fn mouse_click_switches_tab() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_tab(&mut app, "Hello");
        app.current_tab = 0;
        render_screen(&mut app, 100, 10);
        let (start, _) = app.hit.tabs[1];
        app.handle_mouse(click(start + 1, 0));
        assert_eq!(app.current_tab, 1);
        render_screen(&mut app, 100, 10);
        app.handle_mouse(click(1, 0));
        assert_eq!(app.current_tab, 0);
    }

    #[test]
    fn mouse_click_selects_mailbox() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Archive", "/archive")]);
        render_screen(&mut app, 100, 10);
        // Sidebar rows: account header, then "Inbox", then "Archive".
        let y = app.hit.sidebar.y + 2;
        app.handle_mouse(click(2, y));
        assert_eq!(app.current_mb, 1);
    }

    #[test]
    fn mouse_click_selects_then_opens_email() {
        let dir = make_maildir_dir();
        write_test_email(&dir, "a:2,S");
        write_test_email(&dir, "b:2,S");
        let mut app = make_app_with_dirs(&[&dir]);
        render_screen(&mut app, 100, 10);
        let x = app.hit.threads.x + 5;
        let y = app.hit.threads.y + 1;
        app.handle_mouse(click(x, y));
        assert_eq!(app.threads[0].position(), Some((2, 2)));
        assert!(app.tabs.is_empty());
        app.handle_mouse(click(x, y));
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.current_tab, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mouse_wheel_moves_selection_and_mailbox() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Archive", "/archive")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a", "b", "c", "d", "e"]));
        render_screen(&mut app, 100, 10);
        let t = app.hit.threads;
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, t.x + 1, t.y));
        assert_eq!(app.threads[0].position(), Some((1 + WHEEL_STEP, 5)));
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, t.x + 1, t.y));
        assert_eq!(app.threads[0].position(), Some((1, 5)));

        let s = app.hit.sidebar;
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, s.x, s.y));
        assert_eq!(app.current_mb, 1);
    }

    #[test]
    fn mouse_ignored_while_popup_open_and_dismisses_error() {
        let mut app = make_app(vec![mb("Inbox", "/inbox"), mb("Archive", "/archive")]);
        render_screen(&mut app, 100, 10);
        let y = app.hit.sidebar.y + 2;
        app.help = Some(HelpView::new());
        app.handle_mouse(click(2, y));
        assert_eq!(app.current_mb, 0);
        app.help = None;

        app.status_error = Some("boom".to_string());
        app.handle_mouse(click(2, y));
        assert!(app.status_error.is_none());
        assert_eq!(app.current_mb, 0, "dismissing click must not act");
    }

    // ── preview pane ─────────────────────────────────────────────────────────

    fn write_email_with_body(dir: &std::path::Path, filename: &str, body: &str) {
        let content = format!(
            "Message-ID: <{filename}>\r\nFrom: Test <test@example.com>\r\n\
             Subject: Subject {filename}\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\n{body}\r\n"
        );
        std::fs::write(dir.join("new").join(filename), content).unwrap();
    }

    fn preview_id(app: &App) -> Option<&str> {
        app.preview.as_ref().map(|(id, _)| id.as_str())
    }

    #[test]
    fn preview_toggles_and_follows_selection() {
        let dir = make_maildir_dir();
        write_email_with_body(&dir, "a", "First body");
        write_email_with_body(&dir, "b", "Second body");
        let mut app = make_app_with_dirs(&[&dir]);
        let first = app.threads[0].selected().unwrap().parent.message_id.clone();

        app.handle_key(key(KeyCode::Char('p')));
        let screen = render_screen(&mut app, 100, 30).join("\n");
        assert_eq!(preview_id(&app), Some(first.as_str()));
        assert!(screen.contains("body"), "got:\n{screen}");
        assert!(app.hit.preview.height > 0);

        app.handle_key(key(KeyCode::Char('j')));
        render_screen(&mut app, 100, 30);
        assert_ne!(preview_id(&app), Some(first.as_str()));

        // Previewing does not mark emails as read.
        assert!(app.threads[0].selected().unwrap().parent.is_unread());

        app.handle_key(key(KeyCode::Char('p')));
        assert!(app.preview.is_none());
        render_screen(&mut app, 100, 30);
        assert_eq!(app.hit.preview.height, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_scrolls_with_ctrl_e_y() {
        let dir = make_maildir_dir();
        let body: String = (0..100).map(|i| format!("line {i}\r\n")).collect();
        write_email_with_body(&dir, "a", &body);
        let mut app = make_app_with_dirs(&[&dir]);
        app.show_preview = true;
        render_screen(&mut app, 100, 30);
        let screen = render_screen(&mut app, 100, 30).join("\n");
        assert!(screen.contains("line 0"), "got:\n{screen}");
        app.handle_key(ctrl(KeyCode::Char('e')));
        let screen = render_screen(&mut app, 100, 30).join("\n");
        assert!(!screen.contains("line 0"), "got:\n{screen}");
        app.handle_key(ctrl(KeyCode::Char('y')));
        let screen = render_screen(&mut app, 100, 30).join("\n");
        assert!(screen.contains("line 0"), "got:\n{screen}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── pane focus ───────────────────────────────────────────────────────────

    /// Foreground of the cell at (`x`, `y`) after drawing the app.
    fn cell_fg(app: &mut App, w: u16, h: u16, x: u16, y: u16) -> ratatui::style::Color {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| draw::draw(frame, app)).unwrap();
        terminal.backend().buffer()[(x, y)].fg
    }

    #[test]
    fn tab_switches_focus_only_with_preview() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Pane::List);
        app.handle_key(key(KeyCode::Char('p')));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Pane::Preview);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Pane::List);
        app.handle_key(key(KeyCode::Tab));
        // Hiding the preview gives focus back to the list.
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.focus, Pane::List);
    }

    #[test]
    fn focused_preview_scrolls_instead_of_moving_selection() {
        let dir = make_maildir_dir();
        let body: String = (0..100).map(|i| format!("line {i}\r\n")).collect();
        write_email_with_body(&dir, "a", &body);
        write_email_with_body(&dir, "b", &body);
        let mut app = make_app_with_dirs(&[&dir]);
        app.handle_key(key(KeyCode::Char('p')));
        render_screen(&mut app, 100, 30);
        let selected = app.threads[0].position();
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.threads[0].position(), selected);
        let screen = render_screen(&mut app, 100, 30).join("\n");
        assert!(!screen.contains("line 0"), "got:\n{screen}");
        // Non-navigation keys still reach the main view.
        app.handle_key(key(KeyCode::Char('V')));
        assert!(app.threads[0].is_unread_only());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focused_pane_title_is_highlighted() {
        use ratatui::style::Color;
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.threads[0] = ThreadsView::new(make_threads(&["a"]));
        app.show_preview = true;
        render_screen(&mut app, 100, 30);
        let list_y = app.hit.threads.y - 1;
        let preview_y = app.hit.preview.y;
        let x = app.hit.threads.x + 3;
        assert_eq!(cell_fg(&mut app, 100, 30, x, list_y), Color::Cyan);
        assert_eq!(cell_fg(&mut app, 100, 30, x, preview_y), Color::Gray);
        app.focus = Pane::Preview;
        assert_eq!(cell_fg(&mut app, 100, 30, x, list_y), Color::Gray);
        assert_eq!(cell_fg(&mut app, 100, 30, x, preview_y), Color::Cyan);
    }

    #[test]
    fn mouse_click_focuses_pane() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.show_preview = true;
        render_screen(&mut app, 100, 30);
        let p = app.hit.preview;
        app.handle_mouse(click(p.x + 1, p.y + 2));
        assert_eq!(app.focus, Pane::Preview);
        let t = app.hit.threads;
        app.handle_mouse(click(t.x + 1, t.y));
        assert_eq!(app.focus, Pane::List);
    }

    // ── background sending ───────────────────────────────────────────────────

    fn push_compose(app: &mut App, draft: &str) {
        app.tabs.push(Tab::Compose(
            Box::new(Editor::new(draft)),
            ComposeKind::Reply("a:2,S".to_string()),
            0,
        ));
        app.current_tab = app.tabs.len();
    }

    fn pending(app: &mut App, res: anyhow::Result<()>) {
        let tab = app.take_current_tab().unwrap();
        app.pending_sends.push(PendingSend {
            delivery: PendingDelivery::finished(res),
            tab,
            origin: Some(("a:2,S".to_string(), false)),
        });
    }

    #[test]
    fn send_moves_compose_tab_out_while_delivering() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        app.config.accounts[0].smtp.host = "127.0.0.1".to_string();
        app.config.accounts[0].smtp.port = 1;
        app.config.accounts[0].smtp.username = "me@x.com".to_string();
        push_compose(&mut app, "To: bob@x.com\nSubject: Hi\n--- body ---\nHello");
        app.execute_send_action(&SendAction::Send);
        // The UI is free right away; the editor waits in the pending send.
        assert!(app.tabs.is_empty());
        assert_eq!(app.current_tab, 0);
        assert!(app.is_sending());
        assert_eq!(app.poll_timeout(), SPINNER_TICK);
    }

    #[test]
    fn successful_send_flags_original_and_notifies() {
        let dir = make_maildir_dir();
        write_test_email(&dir, "a:2,S");
        let mut app = make_app_with_dirs(&[&dir]);
        push_compose(&mut app, "To: bob@x.com\nSubject: Re\n--- body ---\nHello");
        pending(&mut app, Ok(()));
        app.poll_sends();
        assert!(!app.is_sending());
        assert!(app.tabs.is_empty());
        assert_eq!(app.toast.as_ref().unwrap().message, "Message sent");
        let thread = app.maildirs[0].find_by_id("a:2,S").unwrap();
        assert!(thread.parent.has_mark(Flag::Replied));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_send_restores_compose_tab_and_cancels_quit() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_compose(
            &mut app,
            "To: bob@x.com\nSubject: Keep me\n--- body ---\nHello",
        );
        pending(&mut app, Err(anyhow::anyhow!("SMTP send error: refused")));
        assert!(app.request_quit(), "quit must wait for the pending send");
        assert!(app.quit_requested);
        app.poll_sends();
        assert!(!app.quit_requested);
        assert_eq!(app.current_tab, 1);
        let Some(Tab::Compose(ed, _, _)) = app.tabs.first() else {
            panic!("compose tab not restored");
        };
        assert_eq!(ed.title(), "Keep me");
        assert_eq!(
            app.status_error.as_deref(),
            Some("SMTP send error: refused")
        );
    }

    #[test]
    fn other_key_cancels_deferred_quit() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_compose(&mut app, "To: bob@x.com\nSubject: Hi\n--- body ---\nHello");
        pending(&mut app, Ok(()));
        assert!(app.on_key(key(KeyCode::Char('Q'))));
        assert!(app.quit_requested);
        // Starting a new draft while waiting must not be lost on quit.
        assert!(app.on_key(key(KeyCode::Char('C'))));
        assert!(!app.quit_requested);
        assert_eq!(app.toast.as_ref().unwrap().message, "Quit cancelled");
        assert_eq!(app.tabs.len(), 1);
    }

    /// Open a compose tab with unsaved changes and return to the main view.
    fn push_unsaved_draft(app: &mut App) {
        push_compose(app, "To: bob@x.com\nSubject: Hi\n--- body ---\nHello");
        let Some(Tab::Compose(ed, _, _)) = app.tabs.last_mut() else {
            unreachable!();
        };
        ed.on_key(key(KeyCode::Char('x')));
        assert!(ed.is_modified());
        app.current_tab = 0;
    }

    #[test]
    fn quit_with_unsaved_draft_needs_second_q() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_unsaved_draft(&mut app);
        assert!(app.on_key(key(KeyCode::Char('Q'))));
        assert_eq!(
            app.toast.as_ref().unwrap().message,
            "1 unsaved draft, press Q again to quit"
        );
        assert!(!app.on_key(key(KeyCode::Char('Q'))));
    }

    #[test]
    fn other_key_cancels_quit_confirmation() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_unsaved_draft(&mut app);
        assert!(app.on_key(key(KeyCode::Char('Q'))));
        assert!(app.on_key(key(KeyCode::Char('j'))));
        // The confirmation was reset, so Q warns again instead of quitting.
        assert!(app.on_key(key(KeyCode::Char('Q'))));
    }

    #[test]
    fn quit_with_unmodified_draft_is_immediate() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        push_compose(&mut app, "To: bob@x.com\nSubject: Hi\n--- body ---\nHello");
        app.current_tab = 0;
        assert!(!app.on_key(key(KeyCode::Char('Q'))));
    }

    #[test]
    fn quit_is_immediate_without_pending_sends() {
        let mut app = make_app(vec![mb("Inbox", "/inbox")]);
        assert!(!app.request_quit());
        assert!(!app.quit_requested);
    }

    // ── sidebar width ────────────────────────────────────────────────────────

    #[test]
    fn sidebar_width_never_shrinks() {
        let label = "A-rather-long-mailbox";
        let mut app = make_app(vec![mb(label, "/inbox")]);
        render_screen(&mut app, 100, 10);
        let initial = app.sidebar_width;
        assert!(initial as usize > label.len());
        // The unread filter marker widens the entry...
        app.threads[0].toggle_unread();
        render_screen(&mut app, 100, 10);
        let widened = app.sidebar_width;
        assert!(widened > initial);
        // ...and the sidebar keeps its width once the marker goes away.
        app.threads[0].toggle_unread();
        render_screen(&mut app, 100, 10);
        assert_eq!(app.sidebar_width, widened);
        assert_eq!(app.hit.sidebar.width, widened - 1);
    }
}
