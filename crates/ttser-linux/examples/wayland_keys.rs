//! The user's keyboard for isolated ri3 tests: presses keys by their evdev codes.
//! Each stdin line is a list of codes; `+CODE` only presses and `-CODE` only releases.
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

struct State;

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn main() -> Result<()> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let handle = queue.handle();
    let seat: WlSeat = globals.bind(&handle, 1..=1, ())?;
    let keyboards: ZwpVirtualKeyboardManagerV1 = globals.bind(&handle, 1..=1, ())?;
    let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());
    // ri3 reads the keys of a keyboard without a keymap with the seat's own.
    keyboard.keymap(0, File::open("/dev/null")?.as_fd(), 0);
    for line in io::stdin().lines() {
        for code in line?.split_whitespace() {
            let key = code
                .trim_start_matches(['+', '-'])
                .parse()
                .with_context(|| format!("Invalid key {code}"))?;
            if !code.starts_with('-') {
                keyboard.key(0, key, 1);
            }
            if !code.starts_with('+') {
                keyboard.key(0, key, 0);
            }
        }
        queue.roundtrip(&mut State)?;
        println!("done");
        io::stdout().flush()?;
    }
    Ok(())
}
