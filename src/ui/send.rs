// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
use crate::core::address::Address;
use crate::core::config::Smtp;
use crate::ui::compose::Draft;
use anyhow::anyhow;
use std::sync::mpsc;
use std::time::Instant;

#[derive(Clone, PartialEq)]
pub enum SendAction {
    Send,
    SaveDraft,
    Discard,
}

impl SendAction {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Send => "Send Email",
            Self::SaveDraft => "Save as draft",
            Self::Discard => "Discard",
        }
    }
}

const SMTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// An email being delivered on a background thread.
pub struct PendingDelivery {
    rx: mpsc::Receiver<anyhow::Result<()>>,
    deadline: Instant,
}

impl PendingDelivery {
    /// The delivery result once finished, `None` while still in progress.
    /// A delivery taking longer than its timeout is reported as failed, but
    /// the server may still accept it, so the error warns against a blind
    /// resend.
    pub fn poll(&self) -> Option<anyhow::Result<()>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow!("SMTP send error: worker thread terminated")))
            }
            Err(mpsc::TryRecvError::Empty) if Instant::now() >= self.deadline => Some(Err(
                anyhow!("SMTP send error: timed out, the message may still have been sent"),
            )),
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    /// A delivery that already finished with `res`.
    #[cfg(test)]
    pub fn finished(res: anyhow::Result<()>) -> Self {
        let (tx, rx) = mpsc::channel();
        tx.send(res).unwrap();
        Self {
            rx,
            deadline: Instant::now() + SMTP_TIMEOUT,
        }
    }
}

/// Build the message for `draft` and start delivering it in the
/// background. Errors building the message are returned right away.
pub fn start_send(smtp: &Smtp, draft: &Draft) -> anyhow::Result<PendingDelivery> {
    start_send_with_timeout(smtp, draft, SMTP_TIMEOUT)
}

fn start_send_with_timeout(
    smtp: &Smtp,
    draft: &Draft,
    timeout: std::time::Duration,
) -> anyhow::Result<PendingDelivery> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{SmtpTransport, Transport};

    let from = Address::new(smtp.name.as_deref().unwrap_or(""), &smtp.username);
    let email = draft.build_message(&from.full(), false)?;

    let host = smtp.host.clone();
    let port = smtp.port;
    let creds = Credentials::new(smtp.username.clone(), smtp.password.clone());

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let res = (|| -> anyhow::Result<()> {
            let transport = SmtpTransport::starttls_relay(&host)
                .map_err(|e| anyhow!("SMTP relay error: {e}"))?
                .port(port)
                .credentials(creds)
                .timeout(Some(timeout))
                .build();

            transport
                .send(&email)
                .map_err(|e| anyhow!("SMTP send error: {e}"))?;

            Ok(())
        })();
        let _ = tx.send(res);
    });

    Ok(PendingDelivery {
        rx,
        deadline: Instant::now() + timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn wait(delivery: &PendingDelivery) -> anyhow::Result<()> {
        let start = Instant::now();
        loop {
            if let Some(res) = delivery.poll() {
                return res;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "delivery never finished"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn smtp(port: u16) -> Smtp {
        Smtp {
            host: "127.0.0.1".to_string(),
            port,
            username: "me@example.com".to_string(),
            name: None,
            password: "secret".to_string(),
        }
    }

    fn draft() -> Draft {
        Draft::parse("To: bob@example.com\nSubject: Hi\n--- body ---\nHello")
    }

    #[test]
    fn start_send_reports_build_errors_immediately() {
        let draft = Draft::parse("To: \nSubject: Hi\n--- body ---\nHello");
        assert!(start_send(&smtp(1), &draft).is_err());
    }

    #[test]
    fn delivery_times_out_when_connection_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // Accept one connection and hold it open without speaking SMTP.
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(2));
        });

        let start = Instant::now();
        let delivery =
            start_send_with_timeout(&smtp(port), &draft(), Duration::from_millis(150)).unwrap();
        // Starting the delivery does not wait for the server.
        assert!(start.elapsed() < Duration::from_millis(100));
        let err = wait(&delivery).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "delivery took too long: {:?}",
            start.elapsed()
        );
        assert!(
            err.to_string().contains("SMTP send error"),
            "unexpected error: {err:#}"
        );
        let _ = server.join();
    }

    #[test]
    fn expired_delivery_warns_it_may_have_been_sent() {
        let (tx, rx) = mpsc::channel();
        let delivery = PendingDelivery {
            rx,
            deadline: Instant::now(),
        };
        let err = delivery.poll().unwrap().unwrap_err();
        assert!(err.to_string().contains("may still have been sent"));
        drop(tx);
    }

    #[test]
    fn delivery_fails_when_connection_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || drop(listener.accept()));
        let delivery = start_send(&smtp(port), &draft()).unwrap();
        assert!(wait(&delivery).is_err());
        let _ = server.join();
    }
}
