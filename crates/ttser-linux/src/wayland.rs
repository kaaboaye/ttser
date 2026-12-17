mod client;
mod i3;
pub(crate) mod shortcut;

use crate::review::{self, Parent};
use anyhow::Result;
use client::{Client, TextField};
use i3::I3;
use std::{sync::atomic::AtomicBool, time::Duration};
use ttser_core::{TextOutput, TranscriptReview};

/// A request has to fit into 4096 bytes together with its header.
const MAX_COMMIT_BYTES: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    /// Written into the field by the compositor, without using the clipboard.
    Commit,
    ShiftInsert,
    CtrlShiftV,
}

impl Method {
    fn choose(field: TextField, text: &str) -> Self {
        match field {
            // A terminal runs a committed line break as Enter. Pasting lets it bracket the
            // text, and foot drops commits that arrive while its cursor moves.
            // Shift+Insert would paste the primary selection there.
            TextField::Terminal => Self::CtrlShiftV,
            TextField::Other
                if text.len() <= MAX_COMMIT_BYTES && !text.contains(char::is_control) =>
            {
                Self::Commit
            }
            TextField::Other | TextField::Unknown => Self::ShiftInsert,
        }
    }
}

pub struct WaylandTextOutput {
    paste_delay: Duration,
    review_destination: Option<i64>,
}

impl WaylandTextOutput {
    pub fn new(paste_delay: Duration) -> Result<Self> {
        // Report a missing compositor feature at startup rather than after the first dictation.
        I3::connect()?;
        Client::connect()?;
        Ok(Self {
            paste_delay,
            review_destination: None,
        })
    }
}

impl TranscriptReview for WaylandTextOutput {
    fn review(&mut self, text: &str, cancelled: &AtomicBool) -> Result<Option<String>> {
        self.review_destination = None;
        let destination = I3::connect()?.focused_window()?;
        let approved = review::review(text, Parent::Wayland, cancelled)?;
        self.review_destination = approved.is_some().then_some(destination);
        Ok(approved)
    }
}

impl TextOutput for WaylandTextOutput {
    fn insert(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if let Some(destination) = self.review_destination.take() {
            I3::connect()?.focus(destination)?;
        }
        let mut client = Client::connect()?;
        let (field, input_method) = client.text_field()?;
        let method = Method::choose(field, text);
        eprintln!("Inserting dictation: field={field:?}, method={method:?}");
        match method {
            Method::Commit => client.commit(&input_method, text),
            Method::ShiftInsert | Method::CtrlShiftV => {
                // Keys of a client that is an input method too may bypass the usual path.
                input_method.destroy();
                let keys = if method == Method::CtrlShiftV {
                    client::CTRL_SHIFT_V
                } else {
                    client::SHIFT_INSERT
                };
                client.paste(text, keys, self.paste_delay)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_text_that_cannot_submit_or_run_anything_is_committed() {
        let longest = "x".repeat(MAX_COMMIT_BYTES);
        for (field, text, expected) in [
            (TextField::Other, "Zażółć gęślą 🐢", Method::Commit),
            (TextField::Other, &longest, Method::Commit),
            (
                TextField::Other,
                &format!("{longest}x"),
                Method::ShiftInsert,
            ),
            (TextField::Other, "two\nlines", Method::ShiftInsert),
            (TextField::Other, "a\ttab", Method::ShiftInsert),
            (TextField::Terminal, "ls", Method::CtrlShiftV),
            (TextField::Terminal, "two\nlines", Method::CtrlShiftV),
            (TextField::Unknown, "text", Method::ShiftInsert),
        ] {
            assert_eq!(Method::choose(field, text), expected, "{field:?}");
        }
    }
}
