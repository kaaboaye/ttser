use crate::hotkey::KeyState;
use anyhow::{Context, Result, ensure};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
use ttser_core::runtime::Command;
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xkb::{self, ConnectionExt as _, PerClientFlag},
        xproto::{ConnectionExt as _, GrabMode, ModMask},
    },
    rust_connection::RustConnection,
};

pub struct Hotkey {
    connection: RustConnection,
    keycode: u8,
}

impl Hotkey {
    pub fn new(keycode: u8) -> Result<Self> {
        let (connection, screen) = x11rb::connect(None).context("Connecting X11 hotkey")?;
        let setup = connection.setup();
        ensure!(
            (setup.min_keycode..=setup.max_keycode).contains(&keycode),
            "Hotkey keycode is outside the X11 keymap"
        );
        ensure!(
            connection.xkb_use_extension(1, 0)?.reply()?.supported,
            "XKB is required for push-to-talk"
        );
        // Synthetic auto-repeat releases must never end a physical key hold.
        let flags = connection
            .xkb_per_client_flags(
                xkb::ID::USE_CORE_KBD.into(),
                PerClientFlag::DETECTABLE_AUTO_REPEAT,
                PerClientFlag::DETECTABLE_AUTO_REPEAT,
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
            )?
            .reply()?;
        ensure!(
            flags.value.contains(PerClientFlag::DETECTABLE_AUTO_REPEAT),
            "X11 does not support detectable auto-repeat"
        );
        connection
            .grab_key(
                false,
                setup.roots[screen].root,
                ModMask::ANY,
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .check()
            .context("Grabbing push-to-talk key; remove its i3 start/stop bindings first")?;
        connection.flush()?;
        eprintln!("Hotkey ready: keycode={keycode}; native X11 press/release handling");
        Ok(Self {
            connection,
            keycode,
        })
    }

    pub fn listen(self, mut submit: impl FnMut(Command), shutdown: &AtomicBool) -> Result<()> {
        let mut key = KeyState::default();
        while !shutdown.load(Ordering::Relaxed) {
            let Some(event) = self.connection.poll_for_event()? else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let (pressed, time) = match event {
                Event::KeyPress(event) if event.detail == self.keycode => (true, event.time),
                Event::KeyRelease(event) if event.detail == self.keycode => (false, event.time),
                _ => continue,
            };
            if let Some(command) = key.report(pressed, |repeats| {
                format!(
                    "keycode={}, x11_time={time}, repeats={repeats}",
                    self.keycode
                )
            }) {
                submit(command);
            }
        }
        Ok(())
    }
}
