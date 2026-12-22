//! Editing positions are byte boundaries between user-perceived characters.
use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::terminal::safe;

const MAX_BYTES: usize = 65536;

#[derive(Default)]
pub(super) struct Editor {
    pub text: String,
    cursor: usize,
    history: VecDeque<String>,
    entry: Option<usize>,
    draft: String,
}

impl Editor {
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.entry = None;
        self.draft.clear();
    }

    pub fn remember(&mut self) {
        if !self.text.is_empty() && self.history.back() != Some(&self.text) {
            if self.history.len() == 64 {
                self.history.pop_front();
            }
            self.history.push_back(self.text.clone());
        }
        self.clear();
    }

    pub fn last_word(&self) -> Option<&str> {
        let (before, after) = self.text.split_at(self.cursor);
        if before.ends_with(char::is_whitespace)
            || (!after.is_empty() && !after.starts_with(char::is_whitespace))
        {
            return None;
        }
        before.split_whitespace().next_back()
    }

    pub fn replace_word(&mut self, bytes: usize, replacement: &str) -> Result<(), &'static str> {
        if self.text.len() - bytes + replacement.len() > MAX_BYTES {
            return Err("输入不能超过 64 KiB");
        }
        let start = self.cursor - bytes;
        self.text.replace_range(start..self.cursor, replacement);
        self.cursor = start + replacement.len();
        Ok(())
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor].grapheme_indices(true).next_back().map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.cursor + self.text[self.cursor..].graphemes(true).next().map_or(0, str::len)
    }

    pub fn insert(&mut self, text: &str) -> bool {
        if self.text.len() + text.len() > MAX_BYTES {
            return false;
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        // An insertion next to a combining mark may join the following cluster.
        if self.cursor < self.text.len() {
            self.cursor = self
                .text
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .find(|&i| i >= self.cursor)
                .unwrap_or(self.text.len());
        }
        true
    }

    fn recall(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let i = match (self.entry, older) {
            (None, true) => {
                self.draft.clone_from(&self.text);
                self.history.len() - 1
            },
            (None, false) => return,
            (Some(i), true) => i.saturating_sub(1),
            (Some(i), false) => i + 1,
        };
        self.entry = (i < self.history.len()).then_some(i);
        self.text.clone_from(self.history.get(i).unwrap_or(&self.draft));
        self.cursor = self.text.len();
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if control => self.clear(),
            KeyCode::Char('k') if control => self.text.truncate(self.cursor),
            KeyCode::Char('a') if control => self.cursor = 0,
            KeyCode::Char('e') if control => self.cursor = self.text.len(),
            KeyCode::Char('j') if control => return self.insert("\n"),
            KeyCode::Enter => return self.insert("\n"),
            KeyCode::Home => {
                self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
            },
            KeyCode::End => {
                self.cursor =
                    self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i)
            },
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Backspace => {
                let i = self.previous();
                self.text.replace_range(i..self.cursor, "");
                self.cursor = i;
            },
            KeyCode::Delete => {
                let end = self.next();
                self.text.replace_range(self.cursor..end, "");
            },
            KeyCode::Up => self.recall(true),
            KeyCode::Down => self.recall(false),
            KeyCode::Char(c) if !control && !c.is_control() => return self.insert(&c.to_string()),
            _ => (),
        }
        true
    }

    /// A draft can wrap across rows, but the cursor must remain visible while editing.
    pub fn layout(&self, width: usize) -> (Vec<String>, usize, usize) {
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut cursor = None;
        for (i, cluster) in self.text.grapheme_indices(true) {
            let visible = safe(cluster).replace('\t', "    ");
            let n = visible.width();
            if col > 0 && col + n > width && cluster != "\n" {
                rows.push(String::new());
                col = 0;
            }
            if i == self.cursor {
                cursor = Some((rows.len() - 1, col));
            }
            if cluster == "\n" {
                rows.push(String::new());
                col = 0;
            } else if let Some(line) = rows.last_mut() {
                line.push_str(&visible);
                col += n;
            }
        }
        if col >= width && cursor.is_none() {
            rows.push(String::new());
            col = 0;
        }
        let (row, col) = cursor.unwrap_or((rows.len() - 1, col));
        (rows, row, col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn edit_whole_clusters_and_recover_a_draft() {
        let mut e = Editor::default();
        e.insert("好e\u{301}世");
        e.key(key(KeyCode::Left));
        e.key(key(KeyCode::Backspace));
        assert_eq!(e.text, "好世");
        assert_eq!(e.layout(3), (vec!["好".into(), "世".into()], 1, 0));
        e.insert("文\n");
        e.remember();
        e.insert("未发");
        e.key(key(KeyCode::Up));
        assert_eq!(e.text, "好文\n世");
        e.key(key(KeyCode::Down));
        assert_eq!(e.text, "未发");
        assert!(!e.insert(&"a".repeat(MAX_BYTES)));
        assert_eq!(e.text, "未发");
    }
}
