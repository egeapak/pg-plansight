//! Copy text to the user's clipboard, also from a server without a display.

use arboard::Clipboard;
use crossterm::{clipboard::CopyToClipboard, execute};
use std::io;

/// Many terminals ignore an OSC 52 sequence above about 100 kB, and base64 adds
/// a third.
const MAX_OSC52_BYTES: usize = 74_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// The clipboard of this machine has the text.
    Copied,
    /// The terminal was asked to copy. It never confirms, and some terminals
    /// (and tmux without `set-clipboard on`) ignore the request.
    SentToTerminal,
}

#[derive(Default)]
pub struct ClipboardWriter {
    /// Persistent handle. On X11 the clipboard contents live in the owning
    /// process; dropping a fresh handle right after set_text loses the copy
    /// unless a clipboard manager is running.
    system: Option<Clipboard>,
}

impl ClipboardWriter {
    pub fn copy(&mut self, text: &str) -> Result<CopyOutcome, String> {
        // Without a forwarded display, the system clipboard of an SSH session
        // (if it has one) belongs to the remote machine, not to the user.
        let is_set = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
        let system_error = if is_remote_without_display(is_set) {
            None
        } else {
            match self.copy_to_system(text) {
                Ok(()) => return Ok(CopyOutcome::Copied),
                Err(error) => Some(error),
            }
        };

        if text.len() > MAX_OSC52_BYTES {
            return Err("Too large for the terminal clipboard; press w to save a file".to_string());
        }
        match execute!(io::stdout(), CopyToClipboard::to_clipboard_from(text)) {
            Ok(()) => Ok(CopyOutcome::SentToTerminal),
            Err(error) => {
                let cause = system_error.unwrap_or(error.to_string());
                Err(format!("Cannot copy ({cause}); press w to save a file"))
            }
        }
    }

    fn copy_to_system(&mut self, text: &str) -> Result<(), String> {
        if self.system.is_none() {
            self.system = Some(Clipboard::new().map_err(|e| e.to_string())?);
        }
        self.system
            .as_mut()
            .expect("clipboard initialized above")
            .set_text(text)
            .map_err(|e| e.to_string())
    }
}

fn is_remote_without_display(is_set: impl Fn(&str) -> bool) -> bool {
    (is_set("SSH_CONNECTION") || is_set("SSH_TTY"))
        && !is_set("DISPLAY")
        && !is_set("WAYLAND_DISPLAY")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ssh_without_a_forwarded_display_skips_the_system_clipboard() {
        let remote = |vars: &[&str]| is_remote_without_display(|key| vars.contains(&key));
        assert!(remote(&["SSH_CONNECTION"]));
        assert!(remote(&["SSH_TTY"]));
        assert!(!remote(&["SSH_CONNECTION", "DISPLAY"]));
        assert!(!remote(&["DISPLAY"]));
        assert!(!remote(&[]));
    }
}
