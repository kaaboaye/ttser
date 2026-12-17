use anyhow::{Context, Result, ensure};
use std::{
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME,
    connection::Connection,
    protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, InputFocus},
    rust_connection::RustConnection,
};

pub(super) struct Destination {
    focus: u32,
    root: u32,
    active_atom: u32,
    pub(super) target: u32,
}

impl Destination {
    pub(super) fn capture(connection: &RustConnection) -> Result<Self> {
        let focus = connection.get_input_focus()?.reply()?.focus;
        ensure!(
            focus > 1,
            "Focus a destination field before reviewing dictation"
        );
        let root = connection.query_tree(focus)?.reply()?.root;
        let active_atom = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let active = || -> Result<u32> {
            connection
                .get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)?
                .reply()?
                .value32()
                .and_then(|mut values| values.next())
                .filter(|window| *window > 1)
                .context("Window manager did not report an active destination")
        };
        let target = active()?;
        Ok(Self {
            focus,
            root,
            active_atom,
            target,
        })
    }

    pub(super) fn restore(self, connection: &RustConnection) -> Result<()> {
        let Self {
            focus,
            root,
            active_atom,
            target,
        } = self;
        connection
            .get_window_attributes(target)?
            .reply()
            .context("Dictation destination was closed")?;
        connection
            .send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ClientMessageEvent::new(32, target, active_atom, [2, CURRENT_TIME, 0, 0, 0]),
            )?
            .check()?;
        connection.flush()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while connection
            .get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut values| values.next())
            != Some(target)
        {
            ensure!(
                Instant::now() < deadline,
                "Could not restore dictation destination"
            );
            thread::sleep(Duration::from_millis(10));
        }
        connection
            .set_input_focus(InputFocus::PARENT, focus, CURRENT_TIME)?
            .check()?;
        ensure!(
            connection.get_input_focus()?.reply()?.focus == focus,
            "Dictation destination did not regain focus"
        );
        Ok(())
    }
}
