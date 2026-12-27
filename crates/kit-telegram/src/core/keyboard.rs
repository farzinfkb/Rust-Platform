//! Inline keyboard builder with Telegram's limits enforced at `build`.

use super::types::{InlineKeyboardButton, InlineKeyboardMarkup};

/// Telegram's limit for `callback_data`, in bytes.
pub const MAX_CALLBACK_DATA_BYTES: usize = 64;

/// Why a keyboard would be refused by Telegram; reported before anything is sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyboardError {
    /// Over [`MAX_CALLBACK_DATA_BYTES`].
    #[error("callback_data is {len} bytes, at most {MAX_CALLBACK_DATA_BYTES} allowed")]
    CallbackDataTooLong {
        /// Length in bytes.
        len: usize,
    },
    /// Set, but without a character.
    #[error("callback_data is empty")]
    CallbackDataEmpty,
    /// A button without a label.
    #[error("button text is empty")]
    EmptyText,
    /// A button that would do nothing.
    #[error("button has no action (callback_data, url or copy_text) and is not disabled")]
    NoAction,
}

/// Builder of an inline keyboard. Rows keep insertion order; limits are checked once, in
/// [`Keyboard::build`].
#[derive(Debug, Clone, Default)]
pub struct Keyboard {
    rows: Vec<Vec<InlineKeyboardButton>>,
}

impl Keyboard {
    /// A keyboard with no rows.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a row; an empty row is dropped, so callers can pass conditionally filled lists.
    #[must_use]
    pub fn row(mut self, buttons: impl IntoIterator<Item = InlineKeyboardButton>) -> Self {
        let row: Vec<_> = buttons.into_iter().collect();
        if !row.is_empty() {
            self.rows.push(row);
        }
        self
    }

    /// Whether no row was added. Telegram rejects an empty inline keyboard, so send no markup then.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The markup, or the first button that has no label, no action, or a `callback_data` that is
    /// empty or over 64 bytes (bytes, not characters: Persian letters are two).
    pub fn build(self) -> Result<InlineKeyboardMarkup, KeyboardError> {
        for b in self.rows.iter().flatten() {
            if b.text.trim().is_empty() {
                return Err(KeyboardError::EmptyText);
            }
            match &b.callback_data {
                Some(d) if d.is_empty() => return Err(KeyboardError::CallbackDataEmpty),
                Some(d) if d.len() > MAX_CALLBACK_DATA_BYTES => {
                    return Err(KeyboardError::CallbackDataTooLong { len: d.len() });
                }
                Some(_) => {}
                None if b.url.is_none() && b.copy_text.is_none() && b.disabled.is_none() => {
                    return Err(KeyboardError::NoAction);
                }
                None => {}
            }
        }
        Ok(InlineKeyboardMarkup {
            inline_keyboard: self.rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_rows() {
        let k = Keyboard::new()
            .row([
                InlineKeyboardButton::callback("a", "x:1"),
                InlineKeyboardButton::url("b", "https://example.org"),
            ])
            .row([])
            .row([InlineKeyboardButton::copy_text("c", "T")])
            .row([InlineKeyboardButton::callback("d", "x:2").disabled()])
            .build()
            .unwrap();
        assert_eq!(k.inline_keyboard.len(), 3);
        assert_eq!(k.inline_keyboard[0].len(), 2);
    }

    #[test]
    fn callback_data_limit_is_in_bytes() {
        let ok = "a".repeat(64);
        assert!(
            Keyboard::new()
                .row([InlineKeyboardButton::callback("x", ok)])
                .build()
                .is_ok()
        );
        // 33 two-byte Persian letters = 66 bytes but only 33 chars.
        let long = "ب".repeat(33);
        assert_eq!(
            Keyboard::new()
                .row([InlineKeyboardButton::callback("x", long)])
                .build(),
            Err(KeyboardError::CallbackDataTooLong { len: 66 })
        );
    }

    #[test]
    fn rejects_empty_pieces() {
        let b = |btn| Keyboard::new().row([btn]).build();
        assert_eq!(
            b(InlineKeyboardButton::callback("", "a")),
            Err(KeyboardError::EmptyText)
        );
        assert_eq!(
            b(InlineKeyboardButton::callback("x", "")),
            Err(KeyboardError::CallbackDataEmpty)
        );
        let mut none = InlineKeyboardButton::callback("x", "a");
        none.callback_data = None;
        assert_eq!(b(none), Err(KeyboardError::NoAction));
    }
}
