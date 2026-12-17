//! One insertion's conversation with the compositor.
use anyhow::{Context, Result, ensure};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{MemfdFlags, OFlags, Timespec, fcntl_getfl, fcntl_setfl, memfd_create},
    io::retry_on_intr,
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, OwnedFd},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{ObjectId, WaylandError},
    delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::{
    ext::data_control::v1::client::{
        ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
        ext_data_control_manager_v1::ExtDataControlManagerV1,
        ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
        ext_data_control_source_v1::{self, ExtDataControlSourceV1},
    },
    wp::text_input::zv3::client::zwp_text_input_v3::ContentPurpose,
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_input_method_v2::{self, ZwpInputMethodV2},
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};

/// How long an application may take to announce its text field after regaining focus.
const FIELD_PATIENCE: Duration = Duration::from_millis(500);
/// Clipboard managers read every new selection at once. They must not be mistaken for
/// the destination, which reads only after the keystroke.
const BACKGROUND_READERS: Duration = Duration::from_millis(100);
const OWNER_PATIENCE: Duration = Duration::from_secs(2);
const DESTINATION_PATIENCE: Duration = Duration::from_secs(5);

const TEXT_FORMATS: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];

const SHIFT: u32 = 1 << 0;
const CTRL: u32 = 1 << 2;

/// A key by its evdev code, with X11 modifier bits.
#[derive(Clone, Copy)]
pub(super) struct Chord {
    modifiers: u32,
    key: u32,
}

pub(super) const SHIFT_INSERT: Chord = Chord {
    modifiers: SHIFT,
    key: 110,
};
pub(super) const CTRL_SHIFT_V: Chord = Chord {
    modifiers: CTRL | SHIFT,
    key: 47,
};

/// Both keys are where the codes above say, whatever the user's layout puts there. It has to
/// be a complete keymap: GTK 3 recognizes no shortcuts with one that only has these keys.
const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes { include "evdev" };
xkb_types { include "complete" };
xkb_compatibility { include "complete" };
xkb_symbols { include "pc+us+inet(evdev)" };
};
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextField {
    Terminal,
    Other,
    /// The focused window has no text field or does not tell the compositor about it.
    Unknown,
}

impl TextField {
    fn of(purpose: WEnum<ContentPurpose>) -> Self {
        match purpose {
            WEnum::Value(ContentPurpose::Terminal) => Self::Terminal,
            _ => Self::Other,
        }
    }
}

/// Clipboard data by format, in the owner's order of preference.
type Content = Arc<Vec<(String, Vec<u8>)>>;

#[derive(Default)]
struct State {
    /// What the input method heard, in effect once `done` arrives.
    announced: Option<TextField>,
    field: Option<TextField>,
    /// `done` events so far, which a commit has to name.
    done: u32,
    offers: HashMap<ObjectId, Vec<String>>,
    clipboard: Option<ExtDataControlOfferV1>,
    /// The source serving the clipboard, until another application takes it over.
    owned: Option<ObjectId>,
    reads: Vec<JoinHandle<io::Result<()>>>,
    last_read: Option<Instant>,
}

pub(super) struct Client {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    seat: WlSeat,
    input_methods: ZwpInputMethodManagerV2,
    keyboards: ZwpVirtualKeyboardManagerV1,
    clipboards: ExtDataControlManagerV1,
}

impl Client {
    pub(super) fn connect() -> Result<Self> {
        let connection = Connection::connect_to_env()
            .context("Connecting to Wayland (check WAYLAND_DISPLAY)")?;
        let (globals, queue) = registry_queue_init::<State>(&connection)?;
        let handle = queue.handle();
        Ok(Self {
            seat: require(&globals, &handle)?,
            input_methods: require(&globals, &handle)?,
            keyboards: require(&globals, &handle)?,
            clipboards: require(&globals, &handle)?,
            connection,
            queue,
            state: State::default(),
        })
    }

    fn roundtrip(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Handles events until `ready` or the deadline, and returns which it was.
    fn dispatch_until(
        &mut self,
        deadline: Instant,
        ready: impl Fn(&State) -> bool,
    ) -> Result<bool> {
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            if ready(&self.state) {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            self.connection.flush()?;
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            // `ready` can depend on time as well as on events.
            let timeout = Timespec::try_from(remaining.min(Duration::from_millis(10)))?;
            let readable = retry_on_intr(|| {
                poll(
                    &mut [PollFd::new(&guard.connection_fd(), PollFlags::IN)],
                    Some(&timeout),
                )
            })?;
            if readable > 0 {
                match guard.read() {
                    Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                    result => {
                        result?;
                    }
                }
            }
        }
    }

    /// Connects as an input method to learn what the focused field is.
    pub(super) fn text_field(&mut self) -> Result<(TextField, ZwpInputMethodV2)> {
        let input_method =
            self.input_methods
                .get_input_method(&self.seat, &self.queue.handle(), ());
        self.dispatch_until(Instant::now() + FIELD_PATIENCE, |state| {
            state.field.is_some()
        })?;
        Ok((self.state.field.unwrap_or(TextField::Unknown), input_method))
    }

    pub(super) fn commit(&mut self, input_method: &ZwpInputMethodV2, text: &str) -> Result<()> {
        input_method.commit_string(text.to_owned());
        input_method.commit(self.state.done);
        // The text is lost if the connection closes before the compositor has read it.
        self.roundtrip()
    }

    /// Pastes through the clipboard and gives it back its previous content.
    pub(super) fn paste(mut self, text: &str, keys: Chord, settle: Duration) -> Result<()> {
        let device = self
            .clipboards
            .get_data_device(&self.seat, &self.queue.handle(), ());
        self.roundtrip()?;
        let before = self.state.clipboard.clone();
        let content = match &before {
            Some(offer) => self.read(offer)?,
            None => Content::default(),
        };
        self.roundtrip()?;
        ensure!(
            self.state.clipboard == before,
            "Clipboard changed while preparing dictation"
        );
        let dictation = TEXT_FORMATS.map(|format| (format.to_owned(), text.as_bytes().to_vec()));
        self.own(&device, Arc::new(dictation.into()));
        let pasted = self.press_and_wait(keys, settle);
        // Whatever the user copied meanwhile is newer than what was there before.
        if self.state.owned.is_some() {
            if content.is_empty() {
                self.state.owned = None;
                device.set_selection(None);
                self.roundtrip()?;
            } else {
                self.own(&device, content);
                self.roundtrip()?;
                thread::spawn(move || self.serve());
            }
        }
        pasted
    }

    fn press_and_wait(&mut self, keys: Chord, settle: Duration) -> Result<()> {
        self.dispatch_until(Instant::now() + BACKGROUND_READERS, |_| false)?;
        ensure!(
            self.state.owned.is_some(),
            "Clipboard changed while preparing dictation"
        );
        self.state.reads.clear();
        self.state.last_read = None;
        let keyboard = self.press(keys)?;
        let deadline = Instant::now() + DESTINATION_PATIENCE + settle;
        let delivered = self.dispatch_until(deadline, |state| {
            state.last_read.is_some_and(|at| at.elapsed() >= settle)
                && state.reads.iter().all(JoinHandle::is_finished)
        })?;
        keyboard.destroy();
        let reads = std::mem::take(&mut self.state.reads);
        if !delivered {
            eprintln!(
                "Clipboard timeout: reads={}, unfinished={}",
                reads.len(),
                reads.iter().filter(|read| !read.is_finished()).count()
            );
        }
        ensure!(
            delivered
                && reads
                    .into_iter()
                    .any(|read| matches!(read.join(), Ok(Ok(())))),
            "Destination did not finish reading dictated text from the clipboard"
        );
        Ok(())
    }

    fn press(&mut self, keys: Chord) -> Result<ZwpVirtualKeyboardV1> {
        const XKB_V1: u32 = 1;
        let mut keymap = File::from(memfd_create("ttser-keymap", MemfdFlags::CLOEXEC)?);
        keymap.write_all(KEYMAP.as_bytes())?;
        keymap.write_all(&[0])?;
        let keyboard = self
            .keyboards
            .create_virtual_keyboard(&self.seat, &self.queue.handle(), ());
        keyboard.keymap(XKB_V1, keymap.as_fd(), u32::try_from(KEYMAP.len())? + 1);
        keyboard.modifiers(keys.modifiers, 0, 0, 0);
        keyboard.key(0, keys.key, 1);
        keyboard.key(1, keys.key, 0);
        keyboard.modifiers(0, 0, 0, 0);
        self.roundtrip()?;
        Ok(keyboard)
    }

    /// Reads every format of the clipboard, so that all of them can be offered again.
    fn read(&mut self, offer: &ExtDataControlOfferV1) -> Result<Content> {
        let formats = self
            .state
            .offers
            .get(&offer.id())
            .cloned()
            .unwrap_or_default();
        let mut reads = Vec::new();
        for format in formats {
            let (mut reader, writer) = io::pipe()?;
            offer.receive(format.clone(), writer.as_fd());
            let (finished, result) = mpsc::channel();
            // An owner that never answers must not block dictation forever.
            thread::spawn(move || {
                let mut data = Vec::new();
                let _ = finished.send(reader.read_to_end(&mut data).map(|_| data));
            });
            reads.push((format, result));
        }
        self.connection.flush()?;
        let deadline = Instant::now() + OWNER_PATIENCE;
        let mut content = Vec::new();
        for (format, result) in reads {
            let data = result
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .with_context(|| {
                    format!("Clipboard owner did not deliver {format}; leaving it unchanged")
                })??;
            content.push((format, data));
        }
        Ok(Arc::new(content))
    }

    fn own(&mut self, device: &ExtDataControlDeviceV1, content: Content) {
        let source = self
            .clipboards
            .create_data_source(&self.queue.handle(), content.clone());
        for (format, _) in content.iter() {
            source.offer(format.clone());
        }
        self.state.owned = Some(source.id());
        device.set_selection(Some(&source));
    }

    /// The clipboard has no content of its own: somebody has to answer until the next copy.
    fn serve(mut self) {
        while self.state.owned.is_some() {
            if let Err(error) = self.queue.blocking_dispatch(&mut self.state) {
                eprintln!("Restored clipboard is gone: {error}");
                return;
            }
            self.state.reads.clear();
        }
    }
}

fn require<I>(globals: &GlobalList, handle: &QueueHandle<State>) -> Result<I>
where
    I: Proxy + 'static,
    State: Dispatch<I, ()>,
{
    globals.bind(handle, 1..=1, ()).with_context(|| {
        format!(
            "The Wayland compositor does not offer {}",
            I::interface().name
        )
    })
}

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

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZwpInputMethodManagerV2);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ExtDataControlManagerV1);

impl Dispatch<ZwpInputMethodV2, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_input_method_v2::Event;
        match event {
            Event::Activate => state.announced = Some(TextField::Other),
            Event::Deactivate => state.announced = None,
            Event::ContentType { purpose, .. } => state.announced = Some(TextField::of(purpose)),
            Event::Done => {
                state.done += 1;
                state.field = state.announced;
            }
            // Another input method is running, so the field stays unknown.
            Event::Unavailable => state.field = Some(TextField::Unknown),
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_device_v1::Event;
        match event {
            Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.clipboard, id) {
                    state.offers.remove(&old.id());
                    old.destroy();
                }
            }
            Event::PrimarySelection { id: Some(offer) } => {
                state.offers.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some(formats) = state.offers.get_mut(&offer.id())
        {
            formats.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Content> for State {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        content: &Content,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_source_v1::Event;
        match event {
            Event::Send { mime_type, fd } => {
                let content = content.clone();
                state.last_read = Some(Instant::now());
                // A reader that stalls must not keep others from the clipboard.
                state.reads.push(thread::spawn(move || {
                    let data = content
                        .iter()
                        .find(|(format, _)| *format == mime_type)
                        .map_or(&[][..], |(_, data)| data);
                    deliver(fd, data)
                }));
            }
            Event::Cancelled => {
                if state.owned == Some(source.id()) {
                    state.owned = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

/// Xwayland's clipboard bridge passes a non-blocking pipe, which fills up after 64 KiB.
/// Writing blocks instead, so that a slow reader still gets everything.
fn deliver(fd: OwnedFd, data: &[u8]) -> io::Result<()> {
    fcntl_setfl(&fd, fcntl_getfl(&fd)? - OFlags::NONBLOCK)?;
    File::from(fd).write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_more_than_a_pipe_holds_through_a_non_blocking_pipe() {
        let (mut reader, writer) = io::pipe().unwrap();
        let writer = OwnedFd::from(writer);
        fcntl_setfl(&writer, fcntl_getfl(&writer).unwrap() | OFlags::NONBLOCK).unwrap();
        let data = "Żółw 🐢 ".repeat(12000).into_bytes();
        let sent = data.clone();
        let delivery = thread::spawn(move || deliver(writer, &sent));
        thread::sleep(Duration::from_millis(100));
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        delivery.join().unwrap().unwrap();
        assert_eq!(received, data);
    }

    #[test]
    fn only_terminals_are_treated_as_terminals() {
        assert_eq!(
            TextField::of(WEnum::Value(ContentPurpose::Terminal)),
            TextField::Terminal
        );
        for purpose in [
            WEnum::Value(ContentPurpose::Normal),
            WEnum::Value(ContentPurpose::Password),
            WEnum::Unknown(99),
        ] {
            assert_eq!(TextField::of(purpose), TextField::Other);
        }
    }
}
