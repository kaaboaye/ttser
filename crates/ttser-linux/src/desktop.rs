use crate::{wayland::WaylandTextOutput, x11::X11TextOutput};
use anyhow::Result;
use std::{ffi::OsStr, sync::atomic::AtomicBool, time::Duration};
use ttser_core::{TextOutput, TranscriptReview};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    X11,
    Wayland,
}

impl Session {
    pub fn current() -> Self {
        Self::detect(
            std::env::var_os("WAYLAND_DISPLAY").as_deref(),
            std::env::var_os("XDG_SESSION_TYPE").as_deref(),
        )
    }

    /// Wayland sessions set DISPLAY too, for Xwayland, where X11 calls succeed without
    /// reaching the windows of other Wayland applications.
    fn detect(wayland_display: Option<&OsStr>, session_type: Option<&OsStr>) -> Self {
        if wayland_display.is_some_and(|display| !display.is_empty())
            || session_type == Some(OsStr::new("wayland"))
        {
            Self::Wayland
        } else {
            Self::X11
        }
    }
}

/// Reviews and inserts dictation on the desktop this process runs on.
pub enum DesktopOutput {
    X11(Box<X11TextOutput>),
    Wayland(WaylandTextOutput),
}

impl DesktopOutput {
    pub fn new(session: Session, paste_delay: Duration) -> Result<Self> {
        Ok(match session {
            Session::X11 => Self::X11(Box::new(X11TextOutput::new(paste_delay)?)),
            Session::Wayland => Self::Wayland(WaylandTextOutput::new(paste_delay)?),
        })
    }
}

impl TextOutput for DesktopOutput {
    fn insert(&mut self, text: &str) -> Result<()> {
        match self {
            Self::X11(output) => output.insert(text),
            Self::Wayland(output) => output.insert(text),
        }
    }
}

impl TranscriptReview for DesktopOutput {
    fn review(&mut self, text: &str, cancelled: &AtomicBool) -> Result<Option<String>> {
        match self {
            Self::X11(output) => output.review(text, cancelled),
            Self::Wayland(output) => output.review(text, cancelled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xwayland_does_not_make_a_wayland_session_x11() {
        for (display, session_type, expected) in [
            (None, None, Session::X11),
            (None, Some("x11"), Session::X11),
            (Some(""), Some("x11"), Session::X11),
            (Some("wayland-1"), Some("wayland"), Session::Wayland),
            (Some("wayland-1"), None, Session::Wayland),
            // A service without the display must report that, not fall back to Xwayland.
            (None, Some("wayland"), Session::Wayland),
        ] {
            assert_eq!(
                Session::detect(display.map(OsStr::new), session_type.map(OsStr::new)),
                expected
            );
        }
    }
}
