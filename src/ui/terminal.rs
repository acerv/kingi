// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@suse.com>
//! Terminal setup/teardown helpers that keep the user's shell usable when
//! kingi exits through an error or a panic.

use crossterm::{
    cursor::Show,
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the TUI currently owns the terminal (raw mode + alternate screen).
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Enable raw mode and switch to the alternate screen.
pub fn enter_terminal() -> io::Result<()> {
    enable_raw_mode()?;
    // Mark active before entering the alternate screen so that a failure
    // below still gets raw mode undone by `restore_terminal`.
    ACTIVE.store(true, Ordering::SeqCst);
    execute!(io::stdout(), EnterAlternateScreen)
}

/// Undo `enter_terminal` if `active` is set. Errors are ignored: this runs
/// on error and panic paths. Returns whether anything was restored.
fn restore_with<W: Write>(active: &AtomicBool, out: &mut W) -> bool {
    if !active.swap(false, Ordering::SeqCst) {
        return false;
    }
    let _ = disable_raw_mode();
    let _ = execute!(out, LeaveAlternateScreen, Show);
    true
}

/// Restore the terminal to its normal state. Idempotent: does nothing unless
/// the TUI is active, so the alternate-screen exit is never sent twice.
pub fn restore_terminal() {
    restore_with(&ACTIVE, &mut io::stdout());
}

/// Restores the terminal when dropped, covering every early-return path.
pub struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Install a panic hook that restores the terminal before the panic message
/// is printed. Panics on background threads (sync, send) leave the TUI alone,
/// since the main loop keeps running.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            restore_terminal();
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_is_noop_when_inactive() {
        let active = AtomicBool::new(false);
        let mut buf = Vec::new();
        assert!(!restore_with(&active, &mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn restore_runs_once_when_active() {
        let active = AtomicBool::new(true);
        let mut buf = Vec::new();
        assert!(restore_with(&active, &mut buf));
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains("\x1b[?1049l"),
            "missing leave alt screen: {out:?}"
        );
        assert!(out.contains("\x1b[?25h"), "missing show cursor: {out:?}");

        // A second call must not emit the sequences again.
        let mut buf = Vec::new();
        assert!(!restore_with(&active, &mut buf));
        assert!(buf.is_empty());
    }
}
