//! The parts of ratatui that revu uses. They come from ratatui's own smaller
//! crates, because the `ratatui` crate lists optional backends that put `tokio`
//! and some 90 other crates in `Cargo.lock`. Nothing would build them, but every
//! audit would have to explain them.

use std::io::{self, stdout, Stdout};

pub use ratatui_core::terminal::{Frame, Terminal};
pub use ratatui_core::{buffer, layout, style, text};
pub use ratatui_crossterm::crossterm;

pub mod widgets {
    pub use ratatui_widgets::block::Block;
    pub use ratatui_widgets::borders::Borders;
    pub use ratatui_widgets::clear::Clear;
    pub use ratatui_widgets::paragraph::{Paragraph, Wrap};
}

use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui_crossterm::CrosstermBackend;

pub type DefaultTerminal = Terminal<CrosstermBackend<Stdout>>;

/// Take over the terminal, and give it back if revu panics. Same as
/// `ratatui::init`.
pub fn init() -> DefaultTerminal {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = try_restore();
        hook(info);
    }));
    let start = || {
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        Terminal::new(CrosstermBackend::new(stdout()))
    };
    start().expect("failed to initialize terminal")
}

/// Give the terminal back. Same as `ratatui::try_restore`.
pub fn try_restore() -> io::Result<()> {
    // Raw mode first: leaving it on would hurt more than the alternate screen.
    disable_raw_mode()?;
    execute!(stdout(), LeaveAlternateScreen)
}

#[cfg(test)]
pub mod backend {
    pub use ratatui_core::backend::TestBackend;
}
