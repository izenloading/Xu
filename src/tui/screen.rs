//! An alternate screen on stderr. Untrusted text is sanitized before measuring or painting.
use std::io::{self, Write};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::style::{Color, Print, ResetColor, SetForegroundColor};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{execute, queue};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::terminal::safe;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Normal,
    Muted,
    Accent,
    Good,
    Bad,
    Notice,
}

impl Tone {
    fn color(self) -> Color {
        match self {
            Self::Normal => Color::Reset,
            Self::Muted => Color::AnsiValue(245),
            Self::Accent => Color::Cyan,
            Self::Good => Color::Green,
            Self::Bad => Color::Red,
            Self::Notice => Color::Yellow,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Row(pub Tone, pub String);

pub(super) fn wrap(tone: Tone, text: &str, width: usize, rows: &mut Vec<Row>) {
    let clean = safe(text).replace('\t', "    ");
    for line in clean.split('\n') {
        let (mut start, mut length) = (0, 0);
        for (i, cluster) in line.grapheme_indices(true) {
            let size = cluster.width();
            if length > 0 && length + size > width {
                rows.push(Row(tone, line[start..i].into()));
                start = i;
                length = 0;
            }
            length += size;
        }
        rows.push(Row(tone, line[start..].into()));
    }
}

fn clip(text: &str, width: usize) -> String {
    let mut clean = safe(text).replace(['\n', '\t'], " ");
    if clean.width() > width {
        let mut used = 0;
        for (i, g) in clean.grapheme_indices(true) {
            used += g.width();
            if used >= width {
                clean.truncate(i);
                clean.push('…');
                break;
            }
        }
    }
    clean
}

pub(super) struct Screen {
    last: Vec<Row>,
    color: bool,
    size: (u16, u16),
}

impl Screen {
    pub fn open() -> io::Result<Self> {
        enable_raw_mode()?;
        let screen =
            Self { last: Vec::new(), color: std::env::var_os("NO_COLOR").is_none(), size: (0, 0) };
        execute!(
            io::stderr(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            Hide,
            Clear(ClearType::All)
        )?;
        Ok(screen)
    }

    /// Repaint the lines that differ from the previous frame.
    pub fn paint(&mut self, frame: impl FnOnce(usize, usize) -> Frame) -> io::Result<()> {
        let size = crossterm::terminal::size()?;
        let (width, height) = (usize::from(size.0).saturating_sub(1), usize::from(size.1));
        let mut output = Vec::new();
        if self.size != size {
            self.last.clear();
            self.size = size;
            queue!(output, Clear(ClearType::All))?;
        }
        let (mut rows, cursor) = frame(width, height);
        rows.resize(height, Row(Tone::Normal, String::new()));
        queue!(output, Hide)?;
        for (i, row) in rows.iter().enumerate() {
            if self.last.get(i) == Some(row) {
                continue;
            }
            queue!(output, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
            if self.color {
                queue!(output, SetForegroundColor(row.0.color()))?;
            }
            queue!(output, Print(clip(&row.1, width)))?;
            if self.color {
                queue!(output, ResetColor)?;
            }
        }
        if let Some((x, y)) = cursor {
            queue!(output, MoveTo(x.min(width) as u16, y as u16), Show)?;
        }
        let mut err = io::stderr().lock();
        err.write_all(&output)?;
        err.flush()?;
        self.last = rows;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ =
            execute!(io::stderr(), ResetColor, Show, DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

pub(super) type Frame = (Vec<Row>, Option<(usize, usize)>);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_terminal_controls_or_half_characters() {
        let mut rows = Vec::new();
        wrap(Tone::Normal, "中a文\n\u{1b}]52;ab\u{7}\u{202e}", 5, &mut rows);
        assert_eq!(rows[0].1, "中a文");
        assert!(
            rows.iter().all(|r| r.1.width() <= 5 && !r.1.contains(['\x1b', '\u{7}', '\u{202e}']))
        );
        assert_eq!(clip("汉字abc", 4), "汉…");
    }
}
