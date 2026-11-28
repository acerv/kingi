// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use crate::core::address::Address;
use crate::core::attachment::Attachment;
use crate::core::thread::Email;
use anyhow::Result;

pub(super) const BODY_SENTINEL: &str = "--- body ---";

/// A parsed draft ready to be sent.
pub struct Draft {
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub body: String,
    pub attachments: Vec<Attachment>,
}

impl Draft {
    /// Parse an edited draft string into structured fields.
    pub fn parse(edited: &str) -> Self {
        let mut to = Vec::new();
        let mut cc = Vec::new();
        let mut subject = String::new();
        let mut in_reply_to = None;

        for line in edited.lines().take_while(|l| *l != BODY_SENTINEL) {
            if let Some(val) = line.strip_prefix("To:") {
                to = Address::parse_list(val);
            } else if let Some(val) = line.strip_prefix("Cc:") {
                cc = Address::parse_list(val);
            } else if let Some(val) = line.strip_prefix("Subject:") {
                subject = val.trim().to_string();
            } else if let Some(val) = line.strip_prefix("In-Reply-To:") {
                in_reply_to = Some(val.trim().to_string());
            }
        }

        let body = edited
            .lines()
            .enumerate()
            .find(|(_, l)| *l == BODY_SENTINEL)
            .map(|(i, _)| edited.lines().skip(i + 1).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        let body = body.trim_start_matches('\n').to_string();

        Self {
            to,
            cc,
            subject,
            in_reply_to,
            body,
            attachments: Vec::new(),
        }
    }

    /// Convert this draft into a minimal RFC 2822 email string suitable for
    /// writing into a maildir folder via `Maildir::write_email`.
    pub fn to_rfc2822(&self, from: &str) -> Result<String> {
        let message = self.build_message(from, true)?;
        Ok(String::from_utf8(message.formatted())?)
    }

    pub fn build_message(&self, from: &str, saving_draft: bool) -> Result<lettre::Message> {
        use lettre::message::{MultiPart, SinglePart, header::ContentType};
        let from_addr: Address = from.parse().unwrap();
        let sender = addr_to_mailbox(&from_addr)?;
        let mut builder = lettre::Message::builder()
            .from(sender.clone())
            .subject(&self.subject)
            .message_id(None);
        for addr in &self.to {
            builder = builder.to(addr_to_mailbox(addr)?);
        }
        for addr in &self.cc {
            builder = builder.cc(addr_to_mailbox(addr)?);
        }
        if let Some(irt) = &self.in_reply_to {
            builder = builder.in_reply_to(irt.clone());
        }
        // Drafts can have no recipients; their envelope is never sent.
        if saving_draft {
            builder = builder.envelope(lettre::address::Envelope::new(None, vec![sender.email])?);
        }
        if self.attachments.is_empty() {
            Ok(builder
                .header(ContentType::TEXT_PLAIN)
                .body(self.body.clone())?)
        } else {
            let mut parts = MultiPart::mixed().singlepart(SinglePart::plain(self.body.clone()));
            for attachment in &self.attachments {
                parts = parts.singlepart(attachment.mime_part()?);
            }
            Ok(builder.multipart(parts)?)
        }
    }
}

/// Convert an `Address` into a `lettre::message::Mailbox` without going through
/// `Mailbox::from_str`, which rejects unquoted commas or punctuation in display names.
fn addr_to_mailbox(addr: &Address) -> Result<lettre::message::Mailbox> {
    let name = (!addr.name().is_empty()).then(|| addr.name().to_string());
    let email: lettre::Address = addr.address().parse()?;
    Ok(lettre::message::Mailbox::new(name, email))
}

/// Generate a compose draft for a new email from scratch.
pub fn compose_draft(signature: Option<&str>) -> String {
    let mut draft = format!("To: \nSubject: \n{BODY_SENTINEL}\n");
    if let Some(sig) = signature {
        draft.push_str(&format!("\n--\n{sig}\n"));
    }
    draft
}

/// Extension trait for `Email` covering all compose operations.
pub trait EmailCompose {
    /// Convert this email back into the internal draft text format so it can
    /// be re-opened in the compose editor.
    fn to_draft(&self) -> Result<String>;

    /// Generate a forward draft — empty `To:`, `Fwd:` subject, original body
    /// quoted with an attribution header.
    fn forward_draft(&self, signature: Option<&str>) -> Result<String>;

    /// Generate a reply draft.
    ///
    /// - To: set to the original sender
    /// - Cc: original To: + original Cc:, minus `own_address`
    /// - Subject: prefixed with "Re:" unless already present
    /// - In-Reply-To: referencing this message
    /// - Body: optionally quoted with ">" prefix
    fn reply_draft(
        &self,
        quote: bool,
        own_address: &str,
        signature: Option<&str>,
    ) -> Result<String>;

    /// Generate a reply draft pre-filled with a template body.
    fn quick_reply_draft(
        &self,
        template: &str,
        own_address: &str,
        signature: Option<&str>,
    ) -> Result<String>;
}

impl EmailCompose for Email {
    fn to_draft(&self) -> Result<String> {
        let msg = self.to_message()?;
        let parse_addrs = |a: Option<&mail_parser::Address<'_>>| -> Vec<Address> {
            a.map(|a| a.iter().map(Address::from).collect())
                .unwrap_or_default()
        };
        let to = parse_addrs(msg.to())
            .iter()
            .map(|a| a.full())
            .collect::<Vec<_>>()
            .join(", ");
        let cc = parse_addrs(msg.cc())
            .iter()
            .map(|a| a.full())
            .collect::<Vec<_>>()
            .join(", ");
        let body = msg.body_text(0).map(|t| t.into_owned()).unwrap_or_default();

        let mut draft = format!("To: {to}\n");
        if !cc.is_empty() {
            draft.push_str(&format!("Cc: {cc}\n"));
        }
        draft.push_str(&format!("Subject: {}\n", self.subject));
        if let Some(irt) = &self.in_reply_to {
            draft.push_str(&format!("In-Reply-To: <{irt}>\n"));
        }
        draft.push_str(&format!("{BODY_SENTINEL}\n"));
        draft.push_str(&body);
        Ok(draft)
    }

    fn forward_draft(&self, signature: Option<&str>) -> Result<String> {
        let msg = self.to_message()?;

        let subject = if self.subject.starts_with("Fwd:") || self.subject.starts_with("fwd:") {
            self.subject.clone()
        } else {
            format!("Fwd: {}", self.subject)
        };

        let body = msg.body_text(0).map(|t| t.into_owned()).unwrap_or_default();

        let mut draft = format!("To: \nSubject: {subject}\n{BODY_SENTINEL}\n");
        draft.push_str(&format!(
            "---------- Forwarded message ----------\nFrom: {}\nSubject: {}\n\n",
            self.from.full(),
            self.subject,
        ));
        for line in body.lines() {
            draft.push_str(&format!("> {line}\n"));
        }

        if let Some(sig) = signature {
            draft.push_str(&format!("\n--\n{sig}\n"));
        }

        Ok(draft)
    }

    fn reply_draft(
        &self,
        quote: bool,
        own_address: &str,
        signature: Option<&str>,
    ) -> Result<String> {
        let msg = self.to_message()?;
        let mut draft = reply_headers(self, &msg, own_address);

        draft.push_str(&format!("{}\n", BODY_SENTINEL));

        if quote {
            let body = msg.body_text(0).map(|t| t.into_owned()).unwrap_or_default();
            for line in body.lines() {
                draft.push_str(&format!("> {}\n", line));
            }
        }

        if let Some(sig) = signature {
            draft.push_str(&format!("\n--\n{}\n", sig));
        }

        Ok(draft)
    }

    fn quick_reply_draft(
        &self,
        template: &str,
        own_address: &str,
        signature: Option<&str>,
    ) -> Result<String> {
        let msg = self.to_message()?;
        let mut draft = reply_headers(self, &msg, own_address);

        draft.push_str(&format!("{}\n", BODY_SENTINEL));
        draft.push_str(template);
        if !template.ends_with('\n') {
            draft.push('\n');
        }

        if let Some(sig) = signature {
            draft.push_str(&format!("\n--\n{}\n", sig));
        }

        Ok(draft)
    }
}

fn reply_headers(email: &Email, msg: &mail_parser::Message, own_address: &str) -> String {
    let reply_subject = if email.subject.starts_with("Re:") || email.subject.starts_with("re:") {
        email.subject.clone()
    } else {
        format!("Re: {}", email.subject)
    };

    let parse_addrs = |a: Option<&mail_parser::Address<'_>>| -> Vec<Address> {
        a.map(|a| a.iter().map(Address::from).collect())
            .unwrap_or_default()
    };

    // RFC 5322 §3.6.2: replies must be addressed to `Reply-To:` when present,
    // falling back to `From:` otherwise. This is what makes replies to
    // DMARC-munged mailing-list mail (From: rewritten to the list) reach the
    // real author carried in `Reply-To:`.
    let recipient = email.reply_to.clone().unwrap_or_else(|| email.from.clone());

    let mut cc_addrs: Vec<Address> = parse_addrs(msg.to())
        .into_iter()
        .chain(parse_addrs(msg.cc()))
        .filter(|a| a.address().to_lowercase() != own_address.to_lowercase())
        .filter(|a| a.address().to_lowercase() != recipient.address().to_lowercase())
        .collect();
    let mut seen = std::collections::HashSet::new();
    cc_addrs.retain(|a| seen.insert(a.address().to_lowercase()));
    let cc = cc_addrs
        .iter()
        .map(|a| a.full())
        .collect::<Vec<_>>()
        .join(", ");

    let mut headers = format!("To: {}\nSubject: {}\n", recipient.full(), reply_subject);
    // Never reference a kingi-synthesized ID: it means nothing to others.
    if !email.has_synthetic_id() {
        headers.push_str(&format!("In-Reply-To: <{}>\n", email.message_id));
    }

    if !cc.is_empty() {
        headers.push_str(&format!("Cc: {}\n", cc));
    }

    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── parse_draft ─────────────────────────────────────────────────────────

    #[test]
    fn parse_draft_extracts_all_fields() {
        let text = "To: alice@x.com\nCc: bob@x.com\nSubject: Hello\nIn-Reply-To: <123>\n--- body ---\nHi there";
        let d = Draft::parse(text);
        assert_eq!(d.to.len(), 1);
        assert_eq!(d.to[0].address(), "alice@x.com");
        assert_eq!(d.cc.len(), 1);
        assert_eq!(d.cc[0].address(), "bob@x.com");
        assert_eq!(d.subject, "Hello");
        assert_eq!(d.in_reply_to.as_deref(), Some("<123>"));
        assert_eq!(d.body, "Hi there");
    }

    #[test]
    fn parse_draft_multiple_to() {
        let text = "To: a@x.com, b@x.com\nSubject: Hi\n--- body ---\n";
        let d = Draft::parse(text);
        assert_eq!(d.to.len(), 2);
    }

    #[test]
    fn parse_draft_no_in_reply_to() {
        let text = "To: a@x.com\nSubject: Hi\n--- body ---\nBody";
        let d = Draft::parse(text);
        assert!(d.in_reply_to.is_none());
    }

    #[test]
    fn parse_draft_empty_body() {
        let text = "To: a@x.com\nSubject: Hi\n--- body ---\n";
        let d = Draft::parse(text);
        assert!(d.body.is_empty());
    }

    #[test]
    fn parse_draft_no_sentinel() {
        let text = "To: a@x.com\nSubject: Hi\n";
        let d = Draft::parse(text);
        assert!(d.body.is_empty());
    }

    #[test]
    fn parse_draft_multiline_body() {
        let text = "To: a@x.com\nSubject: Hi\n--- body ---\nLine 1\nLine 2\nLine 3";
        let d = Draft::parse(text);
        assert_eq!(d.body, "Line 1\nLine 2\nLine 3");
    }

    // ── compose_draft ───────────────────────────────────────────────────────

    #[test]
    fn compose_draft_has_required_headers() {
        let draft = compose_draft(None);
        assert!(draft.contains("To: "));
        assert!(draft.contains("Subject: "));
        assert!(draft.contains(BODY_SENTINEL));
    }

    #[test]
    fn compose_draft_roundtrips() {
        let draft = compose_draft(None);
        let d = Draft::parse(&draft);
        assert!(d.to.is_empty());
        assert!(d.subject.is_empty());
        assert!(d.in_reply_to.is_none());
    }

    #[test]
    fn compose_draft_appends_signature() {
        let draft = compose_draft(Some("Best,\nAlice"));
        assert!(draft.contains("\n--\nBest,\nAlice\n"), "got: {draft}");
    }

    // ── draft_to_rfc2822 ────────────────────────────────────────────────────

    #[test]
    fn draft_to_rfc2822_contains_message_id() {
        let text = "To: alice@x.com\nSubject: Hi\n--- body ---\nHello";
        let rfc = Draft::parse(text).to_rfc2822("me@x.com").unwrap();
        assert!(rfc.contains("Message-ID:"), "got: {rfc}");
    }

    #[test]
    fn draft_to_rfc2822_contains_required_headers() {
        let text = "To: alice@x.com\nCc: bob@x.com\nSubject: Hi\n--- body ---\nHello";
        let rfc = Draft::parse(text).to_rfc2822("Me <me@x.com>").unwrap();
        assert!(rfc.contains("From: Me <me@x.com>"), "got: {rfc}");
        assert!(rfc.contains("To: alice@x.com"), "got: {rfc}");
        assert!(rfc.contains("Cc: bob@x.com"), "got: {rfc}");
        assert!(rfc.contains("Subject: Hi"), "got: {rfc}");
    }

    #[test]
    fn draft_to_rfc2822_contains_body() {
        let text = "To: alice@x.com\nSubject: Hi\n--- body ---\nHello world";
        let rfc = Draft::parse(text).to_rfc2822("me@x.com").unwrap();
        assert!(rfc.contains("Hello world"), "got: {rfc}");
    }

    #[test]
    fn draft_to_rfc2822_includes_in_reply_to() {
        let text = "To: alice@x.com\nSubject: Re: Hi\nIn-Reply-To: <abc@x.com>\n--- body ---\n";
        let rfc = Draft::parse(text).to_rfc2822("me@x.com").unwrap();
        assert!(rfc.contains("In-Reply-To: <abc@x.com>"), "got: {rfc}");
    }

    #[test]
    fn build_message_handles_display_names_with_commas_and_punctuation() {
        let text = "To: Doe, John <john@x.com>, Alice (SUSE) <alice@x.com>\nCc: Bob, Jr. <bob@x.com>\nSubject: Re: Hi\n--- body ---\nHello";
        let draft = Draft::parse(text);
        assert_eq!(draft.to.len(), 2);
        assert_eq!(draft.to[0].name(), "Doe, John");
        assert_eq!(draft.to[0].address(), "john@x.com");
        assert_eq!(draft.to[1].name(), "Alice (SUSE)");
        assert_eq!(draft.to[1].address(), "alice@x.com");
        assert_eq!(draft.cc.len(), 1);
        assert_eq!(draft.cc[0].name(), "Bob, Jr.");

        let msg = draft
            .build_message("Surname, Me <me@x.com>", false)
            .unwrap();
        let rfc = String::from_utf8(msg.formatted()).unwrap();
        let parsed = mail_parser::MessageParser::default()
            .parse(rfc.as_bytes())
            .unwrap();
        let to: Vec<_> = parsed.to().unwrap().iter().collect();
        assert_eq!(to.len(), 2);
        assert_eq!(to[0].name(), Some("Doe, John"));
        assert_eq!(to[0].address(), Some("john@x.com"));
        assert_eq!(to[1].name(), Some("Alice (SUSE)"));
        assert_eq!(to[1].address(), Some("alice@x.com"));

        let draft_rfc = draft.to_rfc2822("Surname, Me <me@x.com>").unwrap();
        assert!(draft_rfc.contains("john@x.com"), "got: {draft_rfc}");
    }

    // ── email_to_draft ──────────────────────────────────────────────────────

    fn write_tmp_email(content: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kingi-compose-test-{}-{}.eml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn mime_send_and_draft_preserve_binary_attachments() {
        let path = write_tmp_email("temporary attachment");
        std::fs::write(&path, [0, 1, 2, 255]).unwrap();
        let attachment = Attachment::from_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut draft = Draft::parse("To: a@x.com\nSubject: Documents\n--- body ---\nHello");
        draft.attachments.push(attachment.clone());
        draft.attachments.push(attachment);
        let bytes = draft
            .build_message("Me <me@x.com>", false)
            .unwrap()
            .formatted();
        let msg = mail_parser::MessageParser::default().parse(&bytes).unwrap();
        assert_eq!(msg.body_text(0).unwrap(), "Hello");
        let restored = Attachment::from_message(&msg);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].data, [0, 1, 2, 255]);
        assert_eq!(restored[0].name, draft.attachments[0].name);
        draft.to.clear();
        assert!(draft.build_message("me@x.com", false).is_err());
        let rfc = draft.to_rfc2822("Me <me@x.com>").unwrap();
        let msg = mail_parser::MessageParser::default()
            .parse(rfc.as_bytes())
            .unwrap();
        assert!(msg.to().is_none());
        assert_eq!(Attachment::from_message(&msg)[1].data, [0, 1, 2, 255]);
    }

    #[test]
    fn email_to_draft_restores_to_and_subject() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody text\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.to_draft().unwrap();
        assert!(draft.contains("To: bob@x.com"), "got: {draft}");
        assert!(draft.contains("Subject: Hello"), "got: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn email_to_draft_restores_cc() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nCc: carol@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.to_draft().unwrap();
        assert!(draft.contains("Cc: carol@x.com"), "got: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn email_to_draft_restores_body() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nHello world\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.to_draft().unwrap();
        assert!(draft.contains("Hello world"), "got: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn email_to_draft_roundtrips_via_rfc2822() {
        let original = "To: alice@x.com\nSubject: Test\n--- body ---\nHi there";
        let rfc = Draft::parse(original).to_rfc2822("me@x.com").unwrap();
        let path = write_tmp_email(&rfc);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.to_draft().unwrap();
        assert!(draft.contains("To: alice@x.com"), "got: {draft}");
        assert!(draft.contains("Subject: Test"), "got: {draft}");
        assert!(draft.contains("Hi there"), "got: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    // ── reply_draft Cc behaviour ─────────────────────────────────────────────

    #[test]
    fn reply_draft_cc_includes_original_to() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com, bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        assert!(
            draft.contains("bob@x.com"),
            "original To recipient should be in Cc: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reply_draft_cc_excludes_own_address() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com, bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        let cc_line = draft.lines().find(|l| l.starts_with("Cc:")).unwrap_or("");
        assert!(
            !cc_line.contains("me@x.com"),
            "own address must not appear in Cc: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reply_draft_cc_merges_original_cc() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nCc: carol@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        assert!(
            draft.contains("bob@x.com"),
            "original To should be in Cc: {draft}"
        );
        assert!(
            draft.contains("carol@x.com"),
            "original Cc should be in Cc: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reply_draft_deduplicates_cc() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nCc: bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        let cc_line = draft.lines().find(|l| l.starts_with("Cc:")).unwrap_or("");
        let count = cc_line.matches("bob@x.com").count();
        assert_eq!(count, 1, "bob@x.com must appear only once in Cc: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    // ── reply_draft Reply-To handling ────────────────────────────────────────

    #[test]
    fn reply_draft_prefers_reply_to_over_from() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nReply-To: real@author.com\r\nTo: me@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        let to_line = draft.lines().find(|l| l.starts_with("To:")).unwrap_or("");
        assert!(
            to_line.contains("real@author.com"),
            "To: must use Reply-To address: {draft}"
        );
        assert!(
            !to_line.contains("alice@x.com"),
            "To: must not use From when Reply-To is present: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reply_draft_falls_back_to_from_without_reply_to() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        let to_line = draft.lines().find(|l| l.starts_with("To:")).unwrap_or("");
        assert!(
            to_line.contains("alice@x.com"),
            "To: must fall back to From: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reply_draft_reply_to_recipient_not_duplicated_in_cc() {
        // Munged mailing-list style: From is the list, Reply-To is the author,
        // and the author also appears in the original To.
        let content = "Message-ID: <id@test>\r\nFrom: list@lists.example\r\nReply-To: author@x.com\r\nTo: author@x.com, me@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.reply_draft(false, "me@x.com", None).unwrap();
        let cc_line = draft.lines().find(|l| l.starts_with("Cc:")).unwrap_or("");
        assert!(
            !cc_line.contains("author@x.com"),
            "recipient address must not be duplicated in Cc: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    // ── forward_draft ────────────────────────────────────────────────────────

    #[test]
    fn forward_draft_to_is_empty() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody text\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.forward_draft(None).unwrap();
        let to_line = draft.lines().find(|l| l.starts_with("To:")).unwrap_or("");
        assert_eq!(to_line, "To: ", "To: must be empty: {draft}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn forward_draft_adds_fwd_prefix() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.forward_draft(None).unwrap();
        assert!(
            draft.contains("Subject: Fwd: Hello"),
            "subject must have Fwd: prefix: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn forward_draft_does_not_double_fwd_prefix() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Fwd: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.forward_draft(None).unwrap();
        assert!(
            !draft.contains("Fwd: Fwd:"),
            "subject must not double Fwd: prefix: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn forward_draft_includes_original_body_quoted() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nOriginal body\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.forward_draft(None).unwrap();
        assert!(
            draft.contains("> Original body"),
            "body must be quoted: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn forward_draft_includes_attribution_header() {
        let content = "Message-ID: <id@test>\r\nFrom: Alice <alice@x.com>\r\nTo: bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.forward_draft(None).unwrap();
        assert!(
            draft.contains("Forwarded message"),
            "draft must contain attribution header: {draft}"
        );
        assert!(
            draft.contains("alice@x.com"),
            "attribution must include original sender: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    // ── quick_reply_draft ───────────────────────────────────────────────────

    #[test]
    fn quick_reply_draft_contains_template_body() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email
            .quick_reply_draft("Thanks for the patch!", "me@x.com", None)
            .unwrap();
        assert!(
            draft.contains("Thanks for the patch!"),
            "draft must contain template body: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn quick_reply_draft_has_reply_headers() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com\r\nSubject: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.quick_reply_draft("Acked", "me@x.com", None).unwrap();
        assert!(
            draft.contains("To: alice@x.com"),
            "To must be original sender: {draft}"
        );
        assert!(
            draft.contains("Subject: Re: Hello"),
            "subject must have Re: prefix: {draft}"
        );
        assert!(
            draft.contains("In-Reply-To: <id@test>"),
            "must have In-Reply-To: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn quick_reply_draft_does_not_double_re_prefix() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com\r\nSubject: Re: Hello\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.quick_reply_draft("Acked", "me@x.com", None).unwrap();
        assert!(
            !draft.contains("Re: Re:"),
            "subject must not double Re: prefix: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn quick_reply_draft_cc_excludes_own_address() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com, bob@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email.quick_reply_draft("Thanks", "me@x.com", None).unwrap();
        let cc_line = draft.lines().find(|l| l.starts_with("Cc:")).unwrap_or("");
        assert!(
            !cc_line.contains("me@x.com"),
            "own address must not appear in Cc: {draft}"
        );
        assert!(
            draft.contains("bob@x.com"),
            "other recipients should be in Cc: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn quick_reply_draft_appends_newline_to_template() {
        let content = "Message-ID: <id@test>\r\nFrom: alice@x.com\r\nTo: me@x.com\r\nSubject: Hi\r\nDate: Mon, 01 Jan 2024 00:00:00 +0000\r\n\r\nBody\r\n";
        let path = write_tmp_email(content);
        let email = crate::core::thread::Email::from_file(&path).unwrap();
        let draft = email
            .quick_reply_draft("No trailing newline", "me@x.com", None)
            .unwrap();
        let body_start = draft.find(BODY_SENTINEL).unwrap() + BODY_SENTINEL.len() + 1;
        let body = &draft[body_start..];
        assert!(
            body.starts_with("No trailing newline\n"),
            "template without trailing newline must get one appended: {draft}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
