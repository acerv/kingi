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
/// Whether mouse reporting is requested while the TUI is active.
static MOUSE: AtomicBool = AtomicBool::new(false);

/// Report button presses and the wheel only, in SGR encoding. Motion
/// tracking is left off so moving the mouse does not cause redraws.
const ENABLE_MOUSE: &str = "\x1b[?1000h\x1b[?1006h";
const DISABLE_MOUSE: &str = "\x1b[?1006l\x1b[?1000l";

/// Request mouse reporting on the next `enter_terminal`.
pub fn set_mouse(enabled: bool) {
    MOUSE.store(enabled, Ordering::SeqCst);
}

/// Enable raw mode and switch to the alternate screen.
pub fn enter_terminal() -> io::Result<()> {
    enable_raw_mode()?;
    // Mark active before entering the alternate screen so that a failure
    // below still gets raw mode undone by `restore_terminal`.
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen)?;
    if MOUSE.load(Ordering::SeqCst) {
        out.write_all(ENABLE_MOUSE.as_bytes())?;
        out.flush()?;
    }
    Ok(())
}

/// Undo `enter_terminal` if `active` is set. Errors are ignored: this runs
/// on error and panic paths. Returns whether anything was restored.
fn restore_with<W: Write>(active: &AtomicBool, mouse: bool, out: &mut W) -> bool {
    if !active.swap(false, Ordering::SeqCst) {
        return false;
    }
    let _ = disable_raw_mode();
    if mouse {
        let _ = out.write_all(DISABLE_MOUSE.as_bytes());
    }
    let _ = execute!(out, LeaveAlternateScreen, Show);
    true
}

/// Restore the terminal to its normal state. Idempotent: does nothing unless
/// the TUI is active, so the alternate-screen exit is never sent twice.
pub fn restore_terminal() {
    restore_with(&ACTIVE, MOUSE.load(Ordering::SeqCst), &mut io::stdout());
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
        assert!(!restore_with(&active, true, &mut buf));
        assert!(buf.is_empty());
    }

    #[test]
    fn restore_disables_mouse_only_when_enabled() {
        let active = AtomicBool::new(true);
        let mut buf = Vec::new();
        restore_with(&active, true, &mut buf);
        assert!(String::from_utf8(buf).unwrap().contains(DISABLE_MOUSE));

        let active = AtomicBool::new(true);
        let mut buf = Vec::new();
        restore_with(&active, false, &mut buf);
        assert!(!String::from_utf8(buf).unwrap().contains(DISABLE_MOUSE));
    }

    #[test]
    fn restore_runs_once_when_active() {
        let active = AtomicBool::new(true);
        let mut buf = Vec::new();
        assert!(restore_with(&active, false, &mut buf));
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains("\x1b[?1049l"),
            "missing leave alt screen: {out:?}"
        );
        assert!(out.contains("\x1b[?25h"), "missing show cursor: {out:?}");

        // A second call must not emit the sequences again.
        let mut buf = Vec::new();
        assert!(!restore_with(&active, false, &mut buf));
        assert!(buf.is_empty());
    }
}
