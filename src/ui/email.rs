// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use crate::core::address::Address;
use crate::core::attachment::Attachment;
use crate::core::gpg::{self, CryptoStatus, InlinePgpType, PgpMimeType, VerifyResult};
use crate::core::thread::Email;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Paragraph, Wrap},
};
use time::OffsetDateTime;
use time::macros::format_description;

pub struct EmailView {
    path: std::path::PathBuf,
    message_id: String,
    subject: String,
    from: Vec<Address>,
    to: Vec<Address>,
    cc: Vec<Address>,
    date: String,
    body_lines: Vec<Line<'static>>,
    /// Number of screen rows the body takes once wrapped; updated on draw.
    body_rows: usize,
    /// Width `body_rows` was computed for, to skip re-wrapping each frame.
    body_rows_width: u16,
    scroll: u16,
    raw_body: String,
    /// URLs found in the body, used to turn visible links into hyperlinks.
    urls: Vec<String>,
    crypto_status: CryptoStatus,
    attachments: Vec<Attachment>,
    attachment_selected: Option<usize>,
    save_path: Option<String>,
    attachment_notice: Option<String>,
}

impl EmailView {
    pub fn new(
        email: &Email,
        gpg_binary: &str,
        before_gpg: &mut dyn FnMut(),
        after_gpg: &mut dyn FnMut(),
    ) -> Result<Self> {
        Self::build(email, |msg, attachments| {
            decrypt_or_verify(msg, gpg_binary, before_gpg, after_gpg, attachments)
        })
    }

    /// Build a lightweight view for the preview pane. GPG is never run, so
    /// browsing does not spawn processes or prompt for passphrases;
    /// encrypted emails show a placeholder until opened.
    pub fn preview(email: &Email) -> Result<Self> {
        Self::build(email, |msg, attachments| {
            let body = extract_body(msg);
            let encrypted = gpg::detect_pgp_mime(msg) == Some(PgpMimeType::Encrypted)
                || gpg::detect_inline_pgp(&body) == Some(InlinePgpType::Encrypted);
            if encrypted {
                attachments.clear();
                (
                    format!(
                        "{} {ENCRYPTED_PREVIEW}",
                        crate::ui::utils::icons().encrypted
                    ),
                    CryptoStatus::None,
                )
            } else {
                (body, CryptoStatus::None)
            }
        })
    }

    /// Parse `email` and extract its body with `body_of`, which may decrypt
    /// or verify it and adjust the attachment list.
    fn build(
        email: &Email,
        body_of: impl FnOnce(&mail_parser::Message, &mut Vec<Attachment>) -> (String, CryptoStatus),
    ) -> Result<Self> {
        let msg = email.to_message()?;

        // `Email` already resolved the Message-ID (synthesizing one when the
        // header is missing), so reuse it to stay consistent with the thread
        // list and tab lookups.
        let message_id = email.message_id.clone();

        let from = parse_addr_list(msg.from());
        let to = parse_addr_list(msg.to());
        let cc = parse_addr_list(msg.cc());
        let date = format_date(email.timestamp);

        // Detect and handle PGP content.
        let mut attachments = Attachment::from_message(&msg);
        let (raw_body, crypto_status) = body_of(&msg, &mut attachments);

        let display_body = if raw_body.is_empty() {
            "— no text body —".to_string()
        } else {
            raw_body.clone()
        };
        let body_lines = highlight_body(&display_body);
        let urls = extract_urls(&raw_body);
        let subject = if email.subject.is_empty() {
            "(no subject)".to_string()
        } else {
            email.subject.clone()
        };

        Ok(Self {
            path: email.path().to_path_buf(),
            message_id,
            subject,
            from,
            to,
            cc,
            date,
            body_rows: body_lines.len(),
            body_rows_width: 0,
            body_lines,
            scroll: 0,
            raw_body,
            urls,
            crypto_status,
            attachments,
            attachment_selected: None,
            save_path: None,
            attachment_notice: None,
        })
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    pub fn scroll_up(&mut self, steps: u16) {
        self.scroll = self.scroll.saturating_sub(steps);
    }

    pub fn scroll_down(&mut self, steps: u16) {
        let max = self.max_scroll();
        self.scroll = self.scroll.saturating_add(steps).min(max);
    }

    fn max_scroll(&self) -> u16 {
        self.body_rows.saturating_sub(1).min(u16::MAX as usize) as u16
    }

    pub fn first_line(&mut self) {
        self.scroll = 0;
    }

    pub fn last_line(&mut self) {
        self.scroll = self.max_scroll();
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn message_id(&self) -> &str {
        &self.message_id
    }

    pub fn raw_body(&self) -> &str {
        &self.raw_body
    }

    /// Handle the attachment dialog before the usual email key bindings.
    pub fn attachment_key(&mut self, key: KeyEvent) -> Result<bool> {
        if let Some(ref mut path) = self.save_path {
            match key.code {
                KeyCode::Esc => self.save_path = None,
                KeyCode::Backspace => {
                    path.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    path.push(c);
                }
                KeyCode::Enter => {
                    let attachment = &self.attachments[self.attachment_selected.unwrap()];
                    attachment.save(std::path::Path::new(path))?;
                    self.attachment_notice = Some(format!("Saved to {path}"));
                    self.save_path = None;
                }
                _ => {}
            }
            return Ok(true);
        }
        if let Some(ref mut selected) = self.attachment_selected {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.attachment_selected = None;
                    self.attachment_notice = None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    *selected = (*selected + 1).min(self.attachments.len().saturating_sub(1));
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Enter | KeyCode::Char('s') if !self.attachments.is_empty() => {
                    self.save_path = Some(self.attachments[*selected].name.clone());
                    self.attachment_notice = None;
                }
                _ => {}
            }
            return Ok(true);
        }
        if key.code == KeyCode::Char('a') && key.modifiers == KeyModifiers::NONE {
            self.attachment_selected = Some(0);
            return Ok(true);
        }
        Ok(false)
    }

    fn draw_attachments(&self, frame: &mut ratatui::Frame) {
        let Some(selected) = self.attachment_selected else {
            return;
        };
        let labels: Vec<String> = if self.attachments.is_empty() {
            vec!["No attachments".to_string()]
        } else {
            self.attachments
                .iter()
                .map(|a| format!("{} ({} bytes)", a.name, a.data.len()))
                .collect()
        };
        let title = self
            .attachment_notice
            .as_deref()
            .unwrap_or(" Attachments — Enter: save, Esc: close ");
        crate::ui::draw::draw_list_popup(frame, title, &labels, selected);

        if let Some(path) = &self.save_path {
            let area = frame.area();
            let w = 80u16.min(area.width);
            let h = 5u16.min(area.height);
            let popup = ratatui::layout::Rect::new(
                area.x + area.width.saturating_sub(w) / 2,
                area.y + area.height.saturating_sub(h) / 2,
                w,
                h,
            );
            frame.render_widget(ratatui::widgets::Clear, popup);
            frame.render_widget(
                Paragraph::new(format!("{path}_\nEnter: save (no overwrite) | Esc: cancel"))
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(" Save attachment to "),
                    ),
                popup,
            );
        }
    }
}

/// Render the email view into `area`.
///
/// The area is split into a header block (From/To/Cc/Date) and a scrollable
/// body block below it.
pub fn draw(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, view: &mut EmailView) {
    draw_with(frame, area, view, crate::ui::utils::hyperlinks());
}

/// `draw` with an explicit choice of OSC 8 hyperlinks for the body.
fn draw_with(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    view: &mut EmailView,
    hyperlinks: bool,
) {
    const LABEL: usize = 6;
    // Long recipient lists are truncated so the body stays visible.
    const MAX_SUBJECT_LINES: usize = 2;
    const MAX_ADDR_LINES: usize = 3;

    let card = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .padding(Padding::horizontal(1));
    // Borders and padding take two columns on each side.
    let text_width = (area.width as usize).saturating_sub(4).max(1);
    let value_width = text_width.saturating_sub(LABEL).max(1);

    let from_str = format_addr_list(&view.from);
    let to_str = format_addr_list(&view.to);
    let cc_str = format_addr_list(&view.cc);

    let mut header_text: Vec<Line> =
        wrap_header_field("", view.subject(), text_width, MAX_SUBJECT_LINES)
            .into_iter()
            .map(|l| l.patch_style(Style::default().add_modifier(Modifier::BOLD)))
            .collect();
    header_text.extend(wrap_header_field(
        "From  ",
        &from_str,
        value_width,
        MAX_ADDR_LINES,
    ));
    header_text.extend(wrap_header_field(
        "To    ",
        &to_str,
        value_width,
        MAX_ADDR_LINES,
    ));
    if !view.cc.is_empty() {
        header_text.extend(wrap_header_field(
            "Cc    ",
            &cc_str,
            value_width,
            MAX_ADDR_LINES,
        ));
    }
    header_text.extend(wrap_header_field("Date  ", &view.date, value_width, 1));
    if let Some(line) = crypto_status_line(&view.crypto_status) {
        header_text.push(line);
    }
    if !view.attachments.is_empty() {
        header_text.push(Line::from(Span::styled(
            format!("Attachments: {} (a to list/save)", view.attachments.len()),
            Style::default().fg(Color::Cyan),
        )));
    }

    // Two rows for the card's top and bottom borders.
    let header_height = (header_text.len() + 2) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(header_height), Constraint::Min(0)])
        .split(area);
    frame.render_widget(Paragraph::new(header_text).block(card), chunks[0]);

    // Align the body with the card text, keep room for the scrollbar on
    // the right, and cap the text width so long lines stay readable.
    let body_area = ratatui::layout::Rect {
        x: chunks[1].x + 2,
        width: chunks[1].width.saturating_sub(3).min(BODY_MAX_WIDTH),
        ..chunks[1]
    };
    let body = Paragraph::new(borrow_lines(&view.body_lines)).wrap(Wrap { trim: false });
    if view.body_rows_width != body_area.width {
        view.body_rows = body.line_count(body_area.width);
        view.body_rows_width = body_area.width;
    }

    // Clamp scroll so the last row stays at the bottom.
    let body_height = body_area.height as usize;
    let max_scroll = view.body_rows.saturating_sub(body_height);
    view.scroll = view.scroll.min(max_scroll.min(u16::MAX as usize) as u16);

    frame.render_widget(body.scroll((view.scroll, 0)), body_area);
    if hyperlinks {
        apply_hyperlinks(frame.buffer_mut(), body_area, &view.urls);
    }
    crate::ui::utils::render_scrollbar(
        frame,
        chunks[1],
        view.body_rows,
        body_height,
        view.scroll as usize,
    );
    view.draw_attachments(frame);
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Body shown in the preview pane for encrypted emails, after the icon.
const ENCRYPTED_PREVIEW: &str = "Encrypted email — press Enter to open and decrypt it.";

/// Maximum body text width: 100 columns plus the diff `+`/`-` marker, so
/// patches following the kernel line limit are not wrapped.
const BODY_MAX_WIDTH: u16 = 101;

/// Borrow `lines` without copying their text, so a redraw does not clone
/// the whole body.
fn borrow_lines<'a>(lines: &'a [Line<'static>]) -> Vec<Line<'a>> {
    lines
        .iter()
        .map(|line| {
            Line::from(
                line.spans
                    .iter()
                    .map(|s| Span::styled(s.content.as_ref(), s.style))
                    .collect::<Vec<_>>(),
            )
            .style(line.style)
        })
        .collect()
}

/// Number of quote markers (`>`) at the start of `line`, allowing spaces
/// between them, e.g. `> > text` and `>> text` are both depth 2.
fn quote_depth(line: &str) -> usize {
    line.chars()
        .take_while(|&c| c == '>' || c == ' ')
        .filter(|&c| c == '>')
        .count()
}

/// Style for a quoted line: deeper quotes are progressively dimmer.
fn quote_style(depth: usize) -> Style {
    match depth {
        1 => Style::default().fg(Color::Blue),
        2 => Style::default().fg(crate::ui::utils::DIM_FG),
        _ => Style::default().fg(Color::DarkGray),
    }
}

/// Try to decrypt or verify PGP content, falling back to the plain body.
///
/// The `before_gpg` / `after_gpg` callbacks suspend and restore the TUI so
/// that `pinentry-curses` can access the terminal for passphrase prompts.
fn decrypt_or_verify(
    msg: &mail_parser::Message,
    gpg_binary: &str,
    before_gpg: &mut dyn FnMut(),
    after_gpg: &mut dyn FnMut(),
    attachments: &mut Vec<Attachment>,
) -> (String, CryptoStatus) {
    // 1. Check for PGP/MIME (multipart/encrypted or multipart/signed).
    if let Some(pgp_type) = gpg::detect_pgp_mime(msg) {
        match pgp_type {
            PgpMimeType::Encrypted => {
                // The outer MIME parts are ciphertext, not user attachments.
                attachments.clear();
                before_gpg();
                let result = gpg::decrypt_pgp_mime(msg, gpg_binary);
                after_gpg();
                match result {
                    Ok((decrypted, status)) => {
                        *attachments = Attachment::from_message(&decrypted);
                        return (extract_body(&decrypted), status);
                    }
                    Err(e) => {
                        return (
                            extract_body(msg),
                            CryptoStatus::DecryptFailed(e.to_string()),
                        );
                    }
                }
            }
            PgpMimeType::Signed => {
                before_gpg();
                let result = gpg::verify_pgp_mime(msg, gpg_binary);
                after_gpg();
                match result {
                    Ok((body, status)) => return (body, status),
                    Err(e) => {
                        return (extract_body(msg), CryptoStatus::VerifyFailed(e.to_string()));
                    }
                }
            }
        }
    }

    // 2. Check for inline PGP in the text body.
    let body = extract_body(msg);

    if let Some(inline_type) = gpg::detect_inline_pgp(&body) {
        match inline_type {
            InlinePgpType::Encrypted => {
                before_gpg();
                let result = gpg::decrypt_inline_pgp(&body, gpg_binary);
                after_gpg();
                match result {
                    Ok((decrypted, status)) => return (decrypted, status),
                    Err(e) => return (body, CryptoStatus::DecryptFailed(e.to_string())),
                }
            }
            InlinePgpType::Signed => {
                before_gpg();
                let result = gpg::verify_inline_pgp(&body, gpg_binary);
                after_gpg();
                match result {
                    Ok((verified, status)) => return (verified, status),
                    Err(e) => return (body, CryptoStatus::VerifyFailed(e.to_string())),
                }
            }
        }
    }

    // 3. No PGP content detected.
    (body, CryptoStatus::None)
}

fn extract_body(msg: &mail_parser::Message) -> String {
    let has_plain = msg.text_bodies().any(|p| !p.is_text_html());
    if has_plain {
        msg.body_text(0).map(|t| t.into_owned()).unwrap_or_default()
    } else if let Some(html) = msg.body_html(0) {
        html2text::from_read(html.as_bytes(), 80).unwrap_or_default()
    } else {
        String::new()
    }
}

/// A colored badge such as ` ✔ signed `.
fn badge(text: &str, bg: Color) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default()
            .bg(bg)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD),
    )
}

/// Badge describing a signature verification result, plus the signer.
fn signature_spans(vr: &VerifyResult) -> Vec<Span<'static>> {
    let icons = crate::ui::utils::icons();
    match vr {
        VerifyResult::Good { signer } => vec![
            badge(&format!("{} signed", icons.ok), Color::Green),
            Span::styled(format!(" {signer}"), Style::default().fg(Color::Green)),
        ],
        VerifyResult::Bad { signer } => vec![
            badge(&format!("{} bad signature", icons.error), Color::Red),
            Span::styled(format!(" {signer}"), Style::default().fg(Color::Red)),
        ],
        VerifyResult::Unknown => vec![badge("? unknown signer", Color::Yellow)],
    }
}

/// Build a line of badges for the crypto status, if any.
fn crypto_status_line(status: &CryptoStatus) -> Option<Line<'static>> {
    let icons = crate::ui::utils::icons();
    let decrypted = || badge(&format!("{} decrypted", icons.encrypted), Color::Green);
    let failure = |label: &str, err: &str| {
        vec![
            badge(&format!("{} {label}", icons.error), Color::Red),
            Span::styled(format!(" {err}"), Style::default().fg(Color::Red)),
        ]
    };
    let spans = match status {
        CryptoStatus::None => return None,
        CryptoStatus::Decrypted => vec![decrypted()],
        CryptoStatus::Signed(vr) => signature_spans(vr),
        CryptoStatus::DecryptedAndSigned(vr) => {
            let mut spans = vec![decrypted(), Span::raw(" ")];
            spans.extend(signature_spans(vr));
            spans
        }
        CryptoStatus::DecryptFailed(err) => failure("decryption failed", err),
        CryptoStatus::VerifyFailed(err) => failure("verification failed", err),
    };
    Some(Line::from(spans))
}

/// Parse a `mail_parser` address header into a list of `Address` values.
fn parse_addr_list(list: Option<&mail_parser::Address>) -> Vec<Address> {
    list.map(|addrs| {
        addrs
            .iter()
            .map(|a| {
                Address::new(
                    a.name().unwrap_or_default(),
                    a.address().unwrap_or_default(),
                )
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Format a list of addresses into a comma-separated display string.
fn format_addr_list(addrs: &[Address]) -> String {
    if addrs.is_empty() {
        "—".to_string()
    } else {
        addrs
            .iter()
            .map(|a| a.full())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn format_date(ts: Option<i64>) -> String {
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]");
    match ts.and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok()) {
        Some(dt) => dt.format(fmt).unwrap_or_else(|_| "—".to_string()),
        None => "—".to_string(),
    }
}

fn highlight_body(body: &str) -> Vec<Line<'static>> {
    let mut in_diff = false;
    body.lines()
        .map(|raw| {
            let expanded = expand_tabs(raw);
            if expanded.starts_with("diff ")
                || expanded.starts_with("--- ")
                || expanded.starts_with("+++ ")
            {
                in_diff = true;
            } else if in_diff
                && !expanded.starts_with("@@")
                && !expanded.starts_with('+')
                && !expanded.starts_with('-')
                && !expanded.starts_with(' ')
                && !expanded.is_empty()
            {
                in_diff = false;
            }
            highlight_line_owned(expanded, in_diff)
        })
        .collect()
}

fn expand_tabs(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut col = 0usize;
    for c in s.chars() {
        if c == '\t' {
            let spaces = 8 - (col % 8);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

fn highlight_line_owned(raw: String, in_diff: bool) -> Line<'static> {
    let style = if raw.starts_with("--- ") && in_diff {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if raw.starts_with("+++ ") && in_diff {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else if raw.starts_with("@@") && in_diff {
        Style::default().fg(Color::Cyan)
    } else if raw.starts_with('-') && in_diff {
        Style::default().fg(Color::Red)
    } else if raw.starts_with('+') && in_diff {
        Style::default().fg(Color::Green)
    } else if raw.starts_with('>') {
        quote_style(quote_depth(&raw))
    } else {
        Style::default()
    };
    if !URL_RE.is_match(&raw) {
        return Line::from(Span::styled(raw, style));
    }
    // Split out the URLs so they can be underlined.
    let link = style.add_modifier(Modifier::UNDERLINED);
    let mut spans = Vec::new();
    let mut last = 0;
    for m in URL_RE.find_iter(&raw) {
        let end = m.start() + trim_url(m.as_str()).len();
        if m.start() > last {
            spans.push(Span::styled(raw[last..m.start()].to_string(), style));
        }
        spans.push(Span::styled(raw[m.start()..end].to_string(), link));
        last = end;
    }
    if last < raw.len() {
        spans.push(Span::styled(raw[last..].to_string(), style));
    }
    Line::from(spans)
}

/// `http(s)://` URLs. Control characters (C0, DEL and C1, which some
/// terminals treat as escape sequence delimiters) are excluded so a link
/// target can never inject terminal escape sequences.
static URL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"https?://[^\s<>"'`\p{Cc}]+"#).expect("valid URL regex")
});

/// Drop trailing punctuation that usually ends a sentence rather than the
/// URL, and a closing parenthesis without a matching opening one.
fn trim_url(url: &str) -> &str {
    let mut url = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if url.ends_with(')') && !url.contains('(') {
        url = &url[..url.len() - 1];
    }
    url
}

/// Unique URLs in `body`, in order of appearance.
fn extract_urls(body: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for m in URL_RE.find_iter(body) {
        let url = trim_url(m.as_str());
        if !urls.iter().any(|u| u == url) {
            urls.push(url.to_string());
        }
    }
    urls
}

/// Target of a link whose visible text on one row is `text`: the URL itself,
/// or the full URL when `text` is the start of a URL wrapped onto the next
/// row. Ambiguous prefixes are not linked.
fn resolve_url<'a>(text: &str, urls: &'a [String]) -> Option<&'a str> {
    if let Some(url) = urls.iter().find(|u| *u == text) {
        return Some(url);
    }
    let mut matches = urls.iter().filter(|u| u.starts_with(text));
    match (matches.next(), matches.next()) {
        (Some(url), None) => Some(url),
        _ => None,
    }
}

/// Turn the URLs visible in `area` into OSC 8 hyperlinks, so they can be
/// opened even when wrapped. The first cell of each link holds the escape
/// sequences and the whole link text, with a forced width so the buffer
/// diff skips the cells it covers.
fn apply_hyperlinks(
    buf: &mut ratatui::buffer::Buffer,
    area: ratatui::layout::Rect,
    urls: &[String],
) {
    use ratatui::buffer::CellDiffOption;
    if urls.is_empty() {
        return;
    }
    let mut row = String::new();
    let mut starts: Vec<usize> = Vec::with_capacity(area.width as usize + 1);
    for y in area.top()..area.bottom() {
        row.clear();
        starts.clear();
        for x in area.left()..area.right() {
            starts.push(row.len());
            row.push_str(buf[(x, y)].symbol());
        }
        starts.push(row.len());
        if !row.contains("http") {
            continue;
        }
        // `row` is a copy of the cells, so the buffer can be updated while
        // iterating over the matches.
        for m in URL_RE.find_iter(&row) {
            let text = trim_url(m.as_str());
            let Some(target) = resolve_url(text, urls) else {
                continue;
            };
            let (Ok(first), Ok(end)) = (
                starts.binary_search(&m.start()),
                starts.binary_search(&(m.start() + text.len())),
            ) else {
                continue;
            };
            let Some(width) = std::num::NonZeroU16::new((end - first) as u16) else {
                continue;
            };
            buf[(area.x + first as u16, y)]
                .set_symbol(&format!("\x1b]8;;{target}\x1b\\{text}\x1b]8;;\x1b\\"))
                .set_diff_option(CellDiffOption::ForcedWidth(width));
        }
    }
}

/// Wrap `value` after `label` into lines of `value_width` characters,
/// indenting continuation lines under the value. At most `max_lines` are
/// produced; a truncated value ends with `…`.
fn wrap_header_field<'a>(
    label: &'a str,
    value: &'a str,
    value_width: usize,
    max_lines: usize,
) -> Vec<Line<'a>> {
    let label_style = Style::default().fg(Color::DarkGray);
    let indent = " ".repeat(label.chars().count());
    let mut chars = value.chars().peekable();
    let mut lines = Vec::new();
    loop {
        let mut chunk: String = chars.by_ref().take(value_width).collect();
        let last = lines.len() + 1 == max_lines.max(1);
        if last && chars.peek().is_some() {
            chunk.pop();
            chunk.push('…');
        }
        let lead = if lines.is_empty() {
            Span::styled(label, label_style)
        } else {
            Span::raw(indent.clone())
        };
        lines.push(Line::from(vec![lead, Span::raw(chunk)]));
        if last || chars.peek().is_none() {
            return lines;
        }
    }
}

#[cfg(test)]
impl EmailView {
    pub(crate) fn new_stub(subject: &str) -> Self {
        Self {
            path: std::path::PathBuf::new(),
            message_id: "stub@test".to_string(),
            subject: subject.to_string(),
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: String::new(),
            body_lines: Vec::new(),
            body_rows: 0,
            body_rows_width: 0,
            scroll: 0,
            raw_body: String::new(),
            urls: Vec::new(),
            crypto_status: CryptoStatus::None,
            attachments: Vec::new(),
            attachment_selected: None,
            save_path: None,
            attachment_notice: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::thread::Email;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kingi_email2_test_{}", id));
        std::fs::create_dir_all(dir.join("new")).unwrap();
        dir
    }

    fn write_email(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join("new").join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn full_email(from: &str, to: &str, cc: &str, subject: &str, body: &str) -> String {
        format!(
            "Message-ID: <test@example.com>\r\nFrom: {from}\r\nTo: {to}\r\nCc: {cc}\r\nSubject: {subject}\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\n{body}"
        )
    }

    fn make_view(dir: &Path, content: &str) -> EmailView {
        let path = write_email(dir, "msg", content);
        let email = Email::from_file(&path).unwrap();
        EmailView::new(&email, "gpg", &mut || {}, &mut || {}).unwrap()
    }

    fn rendered_lines(view: &mut EmailView, w: u16, h: u16) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, ratatui::layout::Rect::new(0, 0, w, h), view))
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
    fn attachment_dialog_lists_saves_and_keeps_errors_retryable() {
        let dir = temp_dir();
        let mime = "Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nBody\r\n--x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=report.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nAAEC/w==\r\n--x--\r\n";
        let content = format!(
            "Message-ID: <attachment@test>\r\nFrom: a@x.com\r\nSubject: Document\r\nMIME-Version: 1.0\r\n{mime}"
        );
        let mut view = make_view(&dir, &content);
        assert_eq!(view.raw_body(), "Body");
        assert!(
            rendered_lines(&mut view, 100, 30)
                .iter()
                .any(|line| line.contains("Attachments: 1"))
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(view.attachment_key(key(KeyCode::Char('a'))).unwrap());
        assert!(
            rendered_lines(&mut view, 100, 30)
                .iter()
                .any(|line| line.contains("report.pdf (4 bytes)"))
        );
        view.attachment_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(view.save_path.as_deref(), Some("report.pdf"));
        let path = dir.join("saved.pdf");
        view.save_path = Some(path.to_str().unwrap().to_string());
        view.attachment_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), [0, 1, 2, 255]);
        assert!(view.attachment_notice.is_some());
        view.attachment_key(key(KeyCode::Enter)).unwrap();
        view.save_path = Some(path.to_str().unwrap().to_string());
        assert!(view.attachment_key(key(KeyCode::Enter)).is_err());
        assert!(view.save_path.is_some());
        view.attachment_key(key(KeyCode::Esc)).unwrap();
        view.attachment_key(key(KeyCode::Esc)).unwrap();
        assert!(view.attachment_selected.is_none());
        assert!(!view.attachment_key(key(KeyCode::Char('j'))).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attachment_dialog_handles_messages_without_attachments() {
        let mut view = EmailView::new_stub("Plain email");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        view.attachment_key(key(KeyCode::Char('a'))).unwrap();
        view.attachment_key(key(KeyCode::Down)).unwrap();
        view.attachment_key(key(KeyCode::Enter)).unwrap();
        assert!(view.save_path.is_none());
        assert!(
            rendered_lines(&mut view, 80, 20)
                .iter()
                .any(|line| line.contains("No attachments"))
        );
        view.attachment_key(key(KeyCode::Esc)).unwrap();
        assert!(view.attachment_selected.is_none());
    }

    // ── subject ──────────────────────────────────────────────────────────────

    #[test]
    fn subject_returns_subject() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "My Topic", "body"),
        );
        assert_eq!(view.subject(), "My Topic");
    }

    #[test]
    fn subject_returns_placeholder_when_empty() {
        let dir = temp_dir();
        let path = write_email(
            &dir,
            "msg",
            "Message-ID: <x@x>\r\nFrom: a@x.com\r\nTo: b@x.com\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\nbody",
        );
        let email = Email::from_file(&path).unwrap();
        let view = EmailView::new(&email, "gpg", &mut || {}, &mut || {}).unwrap();
        assert_eq!(view.subject(), "(no subject)");
    }

    // ── new ──────────────────────────────────────────────────────────────────

    #[test]
    fn new_stores_message_id() {
        let dir = temp_dir();
        let path = write_email(
            &dir,
            "msg",
            "Message-ID: <unique-id@example.com>\r\nFrom: a@x.com\r\nTo: b@x.com\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\nbody",
        );
        let email = Email::from_file(&path).unwrap();
        let view = EmailView::new(&email, "gpg", &mut || {}, &mut || {}).unwrap();
        assert_eq!(view.message_id(), "unique-id@example.com");
    }

    #[test]
    fn new_parses_from() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email(
                "Alice <alice@example.com>",
                "bob@example.com",
                "",
                "Hi",
                "body",
            ),
        );
        let from = format_addr_list(&view.from);
        assert!(from.contains("Alice"), "got: {}", from);
    }

    #[test]
    fn new_parses_to() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email(
                "alice@example.com",
                "Bob <bob@example.com>",
                "",
                "Hi",
                "body",
            ),
        );
        let to = format_addr_list(&view.to);
        assert!(to.contains("Bob"), "got: {}", to);
    }

    #[test]
    fn new_parses_cc() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "Carol <carol@x.com>", "Hi", "body"),
        );
        let cc = format_addr_list(&view.cc);
        assert!(cc.contains("Carol"), "got: {}", cc);
    }

    #[test]
    fn new_uses_subject_as_title() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "My Subject", "body"),
        );
        assert_eq!(view.subject, "My Subject");
    }

    #[test]
    fn new_formats_date() {
        let dir = temp_dir();
        let view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "body"));
        assert_eq!(view.date, "2024-01-01 12:00");
    }

    #[test]
    fn new_missing_date_formats_dash() {
        let dir = temp_dir();
        let path = write_email(
            &dir,
            "msg",
            "Message-ID: <x@x>\r\nFrom: a@x.com\r\nTo: b@x.com\r\nSubject: Hi\r\n\r\nbody",
        );
        let email = Email::from_file(&path).unwrap();
        let view = EmailView::new(&email, "gpg", &mut || {}, &mut || {}).unwrap();
        assert_eq!(view.date, "—");
    }

    #[test]
    fn new_populates_body_lines() {
        let dir = temp_dir();
        let view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "Hi", "line one\nline two"),
        );
        assert!(!view.body_lines.is_empty());
    }

    #[test]
    fn new_no_body_uses_placeholder() {
        let dir = temp_dir();
        let path = write_email(
            &dir,
            "msg",
            "Message-ID: <x@x>\r\nFrom: a@x.com\r\nTo: b@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\n",
        );
        let email = Email::from_file(&path).unwrap();
        let view = EmailView::new(&email, "gpg", &mut || {}, &mut || {}).unwrap();
        let text: String = view
            .body_lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("no text body"), "got: {text}");
    }

    #[test]
    fn new_bad_path_returns_error() {
        use std::path::PathBuf;
        let email = Email::new(
            "x",
            None,
            "",
            "",
            None,
            PathBuf::from("/nonexistent/path/msg"),
        );
        assert!(EmailView::new(&email, "gpg", &mut || {}, &mut || {}).is_err());
    }

    // ── scroll ────────────────────────────────────────────────────────────────

    #[test]
    fn scroll_up_at_zero_stays() {
        let dir = temp_dir();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "body"));
        view.scroll_up(1);
        assert_eq!(view.scroll, 0);
    }

    #[test]
    fn scroll_down_capped_at_zero_when_no_max() {
        let dir = temp_dir();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "body"));
        view.scroll_down(1); // scroll_max is 0 by default
        assert_eq!(view.scroll, 0);
    }

    #[test]
    fn scroll_down_increments_within_max() {
        let dir = temp_dir();
        let body = (0..10).map(|i| format!("line {i}\n")).collect::<String>();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &body));
        view.scroll_down(3);
        assert_eq!(view.scroll, 3);
    }

    #[test]
    fn scroll_down_clamps_at_last_line() {
        let dir = temp_dir();
        // 3 body lines → max index = 2
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "a\nb\nc"));
        view.scroll_down(100);
        assert_eq!(view.scroll, 2);
    }

    #[test]
    fn scroll_up_decrements_by_steps() {
        let dir = temp_dir();
        let body = (0..10).map(|i| format!("line {i}\n")).collect::<String>();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &body));
        view.scroll = 7;
        view.scroll_up(3);
        assert_eq!(view.scroll, 4);
    }

    #[test]
    fn scroll_up_clamps_at_zero() {
        let dir = temp_dir();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "body"));
        view.scroll = 2;
        view.scroll_up(10);
        assert_eq!(view.scroll, 0);
    }

    // ── draw ─────────────────────────────────────────────────────────────────

    #[test]
    fn draw_shows_subject_in_title() {
        let dir = temp_dir();
        let mut view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "Important topic", "body"),
        );
        let content: String = rendered_lines(&mut view, 80, 20).join("\n");
        assert!(content.contains("Important topic"), "got:\n{content}");
    }

    #[test]
    fn draw_shows_from_header() {
        let dir = temp_dir();
        let mut view = make_view(
            &dir,
            &full_email("Alice <alice@example.com>", "b@x.com", "", "Hi", "body"),
        );
        let content: String = rendered_lines(&mut view, 80, 20).join("\n");
        assert!(content.contains("Alice"), "got:\n{content}");
    }

    #[test]
    fn draw_shows_body_content() {
        let dir = temp_dir();
        let mut view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "Hi", "Hello from the body"),
        );
        let content: String = rendered_lines(&mut view, 80, 20).join("\n");
        assert!(content.contains("Hello from the body"), "got:\n{content}");
    }

    #[test]
    fn draw_long_body_scrollable() {
        let dir = temp_dir();
        let long_body: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let mut view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "Hi", &long_body),
        );
        // scroll_down is limited to body_lines.len() - 1
        view.scroll_down(1000);
        assert!(view.scroll > 0);
        rendered_lines(&mut view, 80, 20); // must not panic with scroll set
    }

    // ── highlight_body ──────────────────────────────────────────────────────

    fn line_fg(line: &Line) -> Option<Color> {
        line.spans.first().and_then(|s| s.style.fg)
    }

    #[test]
    fn highlight_diff_lines_inside_hunk() {
        let body = "some text\n\
                     diff --git a/foo b/foo\n\
                     --- a/foo\n\
                     +++ b/foo\n\
                     @@ -1,3 +1,3 @@\n\
                     -old line\n\
                     +new line\n\
                      context\n";
        let lines = highlight_body(body);
        assert_eq!(line_fg(&lines[2]), Some(Color::Red), "--- header");
        assert_eq!(line_fg(&lines[3]), Some(Color::Green), "+++ header");
        assert_eq!(line_fg(&lines[4]), Some(Color::Cyan), "@@ hunk");
        assert_eq!(line_fg(&lines[5]), Some(Color::Red), "- removal");
        assert_eq!(line_fg(&lines[6]), Some(Color::Green), "+ addition");
    }

    #[test]
    fn highlight_dash_outside_diff_is_plain() {
        let body = "- item one\n- item two\n+ not a diff\n";
        let lines = highlight_body(body);
        assert_eq!(line_fg(&lines[0]), None, "- outside diff");
        assert_eq!(line_fg(&lines[1]), None, "- outside diff");
        assert_eq!(line_fg(&lines[2]), None, "+ outside diff");
    }

    #[test]
    fn highlight_diff_ends_at_non_diff_line() {
        let body = "diff --git a/f b/f\n\
                     --- a/f\n\
                     +++ b/f\n\
                     @@ -1 +1 @@\n\
                     -old\n\
                     +new\n\
                     This is a normal paragraph.\n\
                     - this is a list item\n";
        let lines = highlight_body(body);
        assert_eq!(line_fg(&lines[4]), Some(Color::Red), "- in diff");
        assert_eq!(line_fg(&lines[5]), Some(Color::Green), "+ in diff");
        assert_eq!(line_fg(&lines[7]), None, "- after diff ended");
    }

    #[test]
    fn highlight_quoted_text_always_colored() {
        let body = "> quoted reply\n- list item\n";
        let lines = highlight_body(body);
        assert_eq!(line_fg(&lines[0]), Some(Color::Blue), "> quote");
        assert_eq!(line_fg(&lines[1]), None, "- outside diff");
    }

    #[test]
    fn quote_depth_counts_markers() {
        assert_eq!(quote_depth("plain"), 0);
        assert_eq!(quote_depth("> one"), 1);
        assert_eq!(quote_depth(">> two"), 2);
        assert_eq!(quote_depth("> > two"), 2);
        assert_eq!(quote_depth(">>> > four"), 4);
        assert_eq!(quote_depth("> a > b"), 1);
    }

    #[test]
    fn highlight_nested_quotes_get_dimmer() {
        let lines = highlight_body("> one\n>> two\n> > two\n>>> three\n");
        assert_eq!(line_fg(&lines[0]), Some(Color::Blue));
        assert_eq!(line_fg(&lines[1]), Some(crate::ui::utils::DIM_FG));
        assert_eq!(line_fg(&lines[2]), Some(crate::ui::utils::DIM_FG));
        assert_eq!(line_fg(&lines[3]), Some(Color::DarkGray));
    }

    // ── crypto badges ───────────────────────────────────────────────────────

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn crypto_status_none_has_no_line() {
        assert!(crypto_status_line(&CryptoStatus::None).is_none());
    }

    #[test]
    fn crypto_status_good_signature_badge() {
        let status = CryptoStatus::Signed(VerifyResult::Good {
            signer: "Alice".to_string(),
        });
        let line = crypto_status_line(&status).unwrap();
        assert_eq!(line_text(&line), " ✔ signed  Alice");
        assert_eq!(line.spans[0].style.bg, Some(Color::Green));
    }

    #[test]
    fn crypto_status_decrypted_and_bad_signature_badges() {
        let status = CryptoStatus::DecryptedAndSigned(VerifyResult::Bad {
            signer: "Mallory".to_string(),
        });
        let line = crypto_status_line(&status).unwrap();
        assert_eq!(line_text(&line), " ⚷ decrypted   ✘ bad signature  Mallory");
        assert_eq!(line.spans[2].style.bg, Some(Color::Red));
    }

    #[test]
    fn crypto_status_failure_shows_error() {
        let status = CryptoStatus::DecryptFailed("no key".to_string());
        let line = crypto_status_line(&status).unwrap();
        assert_eq!(line_text(&line), " ✘ decryption failed  no key");
    }

    // ── body layout ─────────────────────────────────────────────────────────

    #[test]
    fn draw_caps_body_width() {
        let dir = temp_dir();
        let long = "x".repeat(300);
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &long));
        let lines = rendered_lines(&mut view, 200, 20);
        let row = lines.iter().find(|l| l.contains("xxxx")).unwrap();
        assert_eq!(
            row.trim_end(),
            format!("  {}", "x".repeat(BODY_MAX_WIDTH as usize))
        );
    }

    #[test]
    fn last_line_reaches_end_of_wrapped_body() {
        let dir = temp_dir();
        // Three logical lines that wrap into many rows at width 40.
        let body = format!("{}\n{}\nTHE END", "a ".repeat(200), "b ".repeat(200));
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &body));
        rendered_lines(&mut view, 40, 20);
        assert!(view.body_rows > view.body_lines.len());
        view.last_line();
        let lines = rendered_lines(&mut view, 40, 20);
        assert!(
            lines.last().unwrap().contains("THE END"),
            "got:\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn draw_shows_scrollbar_for_long_body() {
        let dir = temp_dir();
        let body: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &body));
        let lines = rendered_lines(&mut view, 80, 20);
        assert!(
            lines.iter().any(|l| l.ends_with('┃')),
            "got:\n{}",
            lines.join("\n")
        );

        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "short"));
        let lines = rendered_lines(&mut view, 80, 20);
        assert!(!lines.iter().any(|l| l.ends_with('┃')));
    }

    // ── header card ─────────────────────────────────────────────────────────

    #[test]
    fn wrap_header_field_indents_continuation_lines() {
        let lines = wrap_header_field("To  ", "abcdefgh", 3, 5);
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(text, ["To  abc", "    def", "    gh"]);
    }

    #[test]
    fn wrap_header_field_truncates_with_ellipsis() {
        let lines = wrap_header_field("Cc  ", "abcdefghij", 3, 2);
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(text, ["Cc  abc", "    de…"]);
        // An exact fit is not truncated.
        let lines = wrap_header_field("Cc  ", "abcdef", 3, 2);
        assert_eq!(line_text(&lines[1]), "    def");
    }

    #[test]
    fn wrap_header_field_empty_value_has_one_line() {
        let lines = wrap_header_field("Date  ", "", 10, 1);
        assert_eq!(lines.len(), 1);
        assert_eq!(line_text(&lines[0]), "Date  ");
    }

    #[test]
    fn draw_header_card_shows_subject_first_and_caps_cc() {
        let dir = temp_dir();
        let cc: Vec<String> = (0..40).map(|i| format!("user{i}@example.com")).collect();
        let mut view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", &cc.join(", "), "Card subject", "Body"),
        );
        let lines = rendered_lines(&mut view, 80, 30);
        assert!(lines[0].starts_with('┌'), "got:\n{}", lines.join("\n"));
        assert!(
            lines[1].contains("Card subject"),
            "got:\n{}",
            lines.join("\n")
        );
        assert!(
            lines[2].contains("From  a@x.com"),
            "got:\n{}",
            lines.join("\n")
        );
        let cc_rows = lines.iter().filter(|l| l.contains("user")).count();
        assert_eq!(cc_rows, 3, "got:\n{}", lines.join("\n"));
        assert!(lines.iter().any(|l| l.contains("  Body")));
    }

    #[test]
    fn draw_header_card_omits_empty_cc() {
        let dir = temp_dir();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "Body"));
        let content = rendered_lines(&mut view, 80, 20).join("\n");
        assert!(!content.contains("Cc "), "got:\n{content}");
    }

    // ── links ───────────────────────────────────────────────────────────────

    #[test]
    fn trim_url_drops_sentence_punctuation() {
        assert_eq!(trim_url("https://a.org/x."), "https://a.org/x");
        assert_eq!(trim_url("https://a.org/x),"), "https://a.org/x");
        assert_eq!(trim_url("https://a.org/f(x)"), "https://a.org/f(x)");
    }

    #[test]
    fn extract_urls_dedups_in_order() {
        let body = "see https://b.org and http://a.org/p?q=1.\nagain https://b.org";
        assert_eq!(extract_urls(body), ["https://b.org", "http://a.org/p?q=1"]);
    }

    #[test]
    fn url_regex_excludes_control_characters() {
        let urls = extract_urls("https://evil.org/\x1b]8;;x");
        assert_eq!(urls, ["https://evil.org/"]);
        // C1 OSC (U+009D) and ST (U+009C), plus DEL.
        let urls =
            extract_urls("https://a.org/\u{9d}8;;x https://b.org/\u{9c}y https://c.org/\x7fz");
        assert_eq!(urls, ["https://a.org/", "https://b.org/", "https://c.org/"]);
    }

    #[test]
    fn resolve_url_exact_prefix_and_ambiguous() {
        let urls = vec![
            "https://lore.kernel.org/all/123".to_string(),
            "https://lore.kernel.org/all/456".to_string(),
        ];
        assert_eq!(
            resolve_url("https://lore.kernel.org/all/123", &urls),
            Some("https://lore.kernel.org/all/123")
        );
        assert_eq!(
            resolve_url("https://lore.kernel.org/all/4", &urls),
            Some("https://lore.kernel.org/all/456")
        );
        assert_eq!(resolve_url("https://lore.kernel.org/all/", &urls), None);
        assert_eq!(resolve_url("https://other.org", &urls), None);
    }

    #[test]
    fn highlight_underlines_urls_keeping_line_style() {
        let lines = highlight_body("> see https://a.org/x. ok\n");
        let spans = &lines[0].spans;
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[1].content, "https://a.org/x");
        assert!(spans[1].style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(spans[1].style.fg, Some(Color::Blue));
        assert_eq!(spans[2].content, ". ok");
    }

    /// Render `view` and return the frame buffer (not the backend's), which
    /// holds the hyperlink cells as built.
    fn frame_buffer(view: &mut EmailView, w: u16, h: u16) -> ratatui::buffer::Buffer {
        use ratatui::{Terminal, backend::TestBackend};
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| draw(frame, frame.area(), view))
            .unwrap()
            .buffer
            .clone()
    }

    fn hyperlink_cells(buf: &ratatui::buffer::Buffer) -> Vec<(String, u16)> {
        use ratatui::buffer::CellDiffOption;
        buf.content()
            .iter()
            .filter_map(|c| match c.diff_option {
                CellDiffOption::ForcedWidth(w) => Some((c.symbol().to_string(), w.get())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn draw_turns_urls_into_hyperlinks() {
        let dir = temp_dir();
        let url = "https://lore.kernel.org/ltp/abc";
        let mut view = make_view(
            &dir,
            &full_email("a@x.com", "b@x.com", "", "Hi", &format!("Link: {url}.")),
        );
        let links = hyperlink_cells(&frame_buffer(&mut view, 80, 20));
        assert_eq!(
            links,
            [(
                format!("\x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\"),
                url.len() as u16
            )]
        );
    }

    #[test]
    fn draw_links_wrapped_url_start_to_full_target() {
        let dir = temp_dir();
        let url = format!("https://example.org/{}", "x".repeat(60));
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", &url));
        let links = hyperlink_cells(&frame_buffer(&mut view, 40, 20));
        assert_eq!(links.len(), 1);
        assert!(
            links[0]
                .0
                .starts_with(&format!("\x1b]8;;{url}\x1b\\https://"))
        );
        assert_eq!(links[0].1, 37);
    }

    #[test]
    fn draw_with_hyperlinks_disabled_keeps_plain_underlined_text() {
        use ratatui::{Terminal, backend::TestBackend};
        let dir = temp_dir();
        let url = "https://lore.kernel.org/ltp/abc";
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", url));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let buf = terminal
            .draw(|frame| draw_with(frame, frame.area(), &mut view, false))
            .unwrap()
            .buffer
            .clone();
        assert!(hyperlink_cells(&buf).is_empty());
        let underlined = buf
            .content()
            .iter()
            .filter(|c| c.modifier.contains(Modifier::UNDERLINED))
            .count();
        assert_eq!(underlined, url.len());
    }

    #[test]
    fn draw_without_urls_has_no_hyperlinks() {
        let dir = temp_dir();
        let mut view = make_view(&dir, &full_email("a@x.com", "b@x.com", "", "Hi", "plain"));
        assert!(hyperlink_cells(&frame_buffer(&mut view, 80, 20)).is_empty());
    }

    // ── preview ─────────────────────────────────────────────────────────────

    #[test]
    fn preview_shows_plain_body() {
        let dir = temp_dir();
        let path = write_email(
            &dir,
            "msg",
            &full_email("a@x.com", "b@x.com", "", "Hi", "Preview body"),
        );
        let view = EmailView::preview(&Email::from_file(&path).unwrap()).unwrap();
        assert_eq!(view.raw_body(), "Preview body");
        assert_eq!(view.crypto_status, CryptoStatus::None);
    }

    #[test]
    fn preview_hides_pgp_mime_encrypted_body() {
        let dir = temp_dir();
        let content = "Message-ID: <enc@test>\r\nFrom: a@x.com\r\nSubject: Secret\r\n\
            MIME-Version: 1.0\r\n\
            Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=b\r\n\r\n\
            --b\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n\
            --b\r\nContent-Type: application/octet-stream\r\n\r\n\
            -----BEGIN PGP MESSAGE-----\r\nabc\r\n-----END PGP MESSAGE-----\r\n--b--\r\n";
        let path = write_email(&dir, "msg", content);
        let view = EmailView::preview(&Email::from_file(&path).unwrap()).unwrap();
        assert!(view.raw_body().ends_with(ENCRYPTED_PREVIEW));
        assert!(view.attachments.is_empty());
    }

    #[test]
    fn preview_hides_inline_encrypted_body() {
        let dir = temp_dir();
        let body = "-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----\n";
        let path = write_email(
            &dir,
            "msg",
            &full_email("a@x.com", "b@x.com", "", "Hi", body),
        );
        let view = EmailView::preview(&Email::from_file(&path).unwrap()).unwrap();
        assert!(view.raw_body().ends_with(ENCRYPTED_PREVIEW));
    }

    // ── extract_body ────────────────────────────────────────────────────────

    fn parse_msg(raw: &str) -> mail_parser::Message<'_> {
        mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .unwrap()
    }

    #[test]
    fn extract_body_plain_text() {
        let raw = concat!(
            "From: a@x.com\r\n",
            "To: b@x.com\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Hello plain",
        );
        let msg = parse_msg(raw);
        let body = extract_body(&msg);
        assert!(body.contains("Hello plain"), "got: {body}");
    }

    #[test]
    fn extract_body_html_shows_links() {
        let raw = concat!(
            "From: a@x.com\r\n",
            "To: b@x.com\r\n",
            "Content-Type: text/html\r\n",
            "\r\n",
            "<p>Click <a href=\"https://example.com\">here</a></p>",
        );
        let msg = parse_msg(raw);
        let body = extract_body(&msg);
        assert!(body.contains("[1]: https://example.com"), "got: {body}");
    }

    #[test]
    fn extract_body_prefers_plain_over_html() {
        let raw = concat!(
            "From: a@x.com\r\n",
            "To: b@x.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=\"bnd\"\r\n",
            "\r\n",
            "--bnd\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Plain version\r\n",
            "--bnd\r\n",
            "Content-Type: text/html\r\n",
            "\r\n",
            "<p>HTML <a href=\"https://example.com\">link</a></p>\r\n",
            "--bnd--",
        );
        let msg = parse_msg(raw);
        let body = extract_body(&msg);
        assert!(body.contains("Plain version"), "got: {body}");
    }
}
