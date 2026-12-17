use crate::{desktop::Session, wayland, x11};
use anyhow::{Result, ensure};
use std::sync::atomic::AtomicBool;
use ttser_core::runtime::Command;

/// Scroll Lock on the usual X11 keymap.
const DEFAULT_KEYCODE: u8 = 78;

/// The push-to-talk key, taken from the desktop for as long as this lives.
pub enum Hotkey {
    X11(x11::hotkey::Hotkey),
    Wayland(wayland::shortcut::Shortcut),
}

impl Hotkey {
    pub fn new(session: Session, keycode: Option<u8>) -> Result<Self> {
        match session {
            Session::X11 => {
                x11::hotkey::Hotkey::new(keycode.unwrap_or(DEFAULT_KEYCODE)).map(Self::X11)
            }
            Session::Wayland => {
                ensure!(
                    keycode.is_none(),
                    "--hotkey-keycode works on X11 only; on Wayland the desktop assigns the key"
                );
                wayland::shortcut::Shortcut::new().map(Self::Wayland)
            }
        }
    }

    /// Submits Start and Stop in the order of the key events, from a single consumer, even
    /// when microphone startup or the response to a command is delayed.
    pub fn listen(self, submit: impl FnMut(Command), shutdown: &AtomicBool) -> Result<()> {
        match self {
            Self::X11(hotkey) => hotkey.listen(submit, shutdown),
            Self::Wayland(shortcut) => shortcut.listen(submit, shutdown),
        }
    }
}

#[derive(Default)]
pub(crate) struct KeyState {
    held: bool,
    repeats: u32,
}

impl KeyState {
    fn update(&mut self, pressed: bool) -> Option<Command> {
        if self.held == pressed {
            if pressed {
                self.repeats = self.repeats.saturating_add(1);
            }
            return None;
        }
        self.held = pressed;
        if pressed {
            self.repeats = 0;
            Some(Command::Start)
        } else {
            Some(Command::Stop)
        }
    }

    pub(crate) fn report(
        &mut self,
        pressed: bool,
        details: impl FnOnce(u32) -> String,
    ) -> Option<Command> {
        let command = self.update(pressed)?;
        eprintln!("Hotkey {command:?}: {}", details(self.repeats));
        Some(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_produce_exactly_one_ordered_pair_despite_repeats() {
        let mut key = KeyState::default();
        assert!(key.update(false).is_none());
        for _ in 0..5 {
            assert!(matches!(key.update(true), Some(Command::Start)));
            for _ in 0..100 {
                assert!(key.update(true).is_none());
            }
            assert!(matches!(key.update(false), Some(Command::Stop)));
            assert_eq!(key.repeats, 100);
            assert!(key.update(false).is_none());
        }
    }

    #[test]
    fn wayland_rejects_an_x11_keycode_instead_of_ignoring_it() {
        let error = Hotkey::new(Session::Wayland, Some(96)).err().unwrap();
        assert!(error.to_string().contains("X11 only"));
    }
}
