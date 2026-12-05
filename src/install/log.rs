//! Install and uninstall output: console lines, the window, and install.log.

use std::io::Write;
use std::time::SystemTime;

use super::gui::{self, Event, Mark};
use super::text::utc_timestamp;

/// Install and uninstall output. The console or the window shows one plain line per step;
/// everything, including the technical detail, is also appended to
/// %ProgramData%\nts-time\install.log once that directory is known to be protected.
#[derive(Default)]
pub(super) struct Log {
    pub(super) file: Option<std::fs::File>,
    /// The window, when there is one: each step also goes there.
    pub(super) window: Option<gui::Sink>,
    /// A step's label is on screen and its outcome not yet.
    pub(super) open: bool,
    /// The open step's label, and the width of what is on screen for it now.
    pub(super) label: String,
    pub(super) shown: usize,
}

/// Progress text is redrawn in place only in a console window; redirected output (a CI log,
/// a file) gets each step once, without carriage returns.
pub(super) fn redraw_allowed() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

impl Log {
    /// To the log file only.
    pub(super) fn detail(&mut self, text: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{} {text}", utc_timestamp(SystemTime::now()));
        }
    }
    /// A step starts: "  Label... ", with its outcome to follow on the same line.
    pub(super) fn begin(&mut self, label: &str) {
        self.begin_showing(label, label);
    }
    /// Like `begin`, but shows `running` (the label plus a hint or a counter) until the step
    /// ends; the finished line then has only the label and the outcome.
    pub(super) fn begin_showing(&mut self, label: &str, running: &str) {
        self.close_line();
        self.open = true;
        self.label = label.to_string();
        self.shown = 0;
        self.detail(label);
        if let Some(w) = &self.window {
            w.send(Event::Begin(label.to_string()));
        }
        self.progress(running);
    }
    /// Replaces the open step's text, in a console window.
    pub(super) fn progress(&mut self, running: &str) {
        if let Some(w) = &self.window {
            w.send(Event::Progress(running.to_string()));
        }
        let redraw = redraw_allowed();
        if self.shown > 0 && !redraw {
            return;
        }
        // Without redraws the hint could never be taken back, so only the label is printed.
        let text = format!("  {}... ", if redraw { running } else { &self.label });
        if self.shown == 0 {
            print!("{text}");
        } else {
            print!("\r{text:<width$}", width = self.shown);
        }
        let _ = std::io::stdout().flush();
        self.shown = self.shown.max(text.chars().count());
    }
    /// The open step finished as intended.
    pub(super) fn end(&mut self, outcome: &str) {
        self.finish(Mark::Done, outcome);
    }
    /// The open step finished, but not fully; setup or uninstall goes on.
    pub(super) fn warn(&mut self, outcome: &str) {
        self.finish(Mark::Warning, outcome);
    }
    /// The open step failed.
    pub(super) fn fail(&mut self, outcome: &str) {
        self.finish(Mark::Failed, outcome);
    }
    pub(super) fn finish(&mut self, mark: Mark, outcome: &str) {
        if let Some(w) = &self.window
            && self.open
        {
            w.send(Event::End(mark, outcome.to_string()));
        }
        if !self.open {
            println!("  {outcome}");
        } else if redraw_allowed() {
            let text = format!("  {}... ", self.label);
            print!("\r{:<width$}", "", width = self.shown);
            println!("\r{text}{outcome}");
        } else {
            println!("{outcome}");
        }
        self.open = false;
        self.detail(&format!("  -> {outcome}"));
    }
    pub(super) fn close_line(&mut self) {
        if self.open {
            println!();
            self.open = false;
        }
    }
    /// A paragraph after the steps.
    pub(super) fn say(&mut self, text: &str) {
        self.say_in_window(text, text);
    }
    /// Like `say`, but the window gets `window_text`: its title already says what `text`
    /// starts with ("Setup stopped", say).
    pub(super) fn say_in_window(&mut self, text: &str, window_text: &str) {
        self.close_line();
        println!("{text}");
        self.detail(text);
        if let Some(w) = &self.window {
            w.send(Event::Say(window_text.to_string()));
        }
    }
}
