//! Push-to-talk through the desktop's GlobalShortcuts portal.
use crate::{APP_ID, hotkey::KeyState};
use anyhow::{Context, Result, bail};
use futures_lite::{StreamExt, future::poll_once};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use ttser_core::runtime::Command;
use zbus::{Connection, Message, MessageStream, OwnedObjectPath, OwnedVariant, Variant, block_on};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";

const SHORTCUT_ID: &str = "push-to-talk";
const PREFERRED_TRIGGER: &str = "Scroll_Lock";

type Properties = HashMap<String, OwnedVariant>;

#[derive(Debug)]
enum Event {
    /// The answer to the request with this path; zero means success.
    Response {
        request: String,
        code: u32,
        results: Properties,
    },
    Key {
        pressed: bool,
        time: u64,
    },
    Changed(String),
    /// The portal forgot this session, for example because it was restarted.
    Lost,
}

pub struct Shortcut {
    connection: Connection,
    messages: MessageStream,
    session: OwnedObjectPath,
}

impl Shortcut {
    pub fn new() -> Result<Self> {
        let connection = block_on(Connection::session()).context("Connecting to D-Bus")?;
        let mut messages = MessageStream::from(&connection);
        block_on(watch_portal(&connection))?;
        // The portal only serves applications it can name. This has to be the first call.
        call(
            &connection,
            "org.freedesktop.host.portal.Registry",
            "Register",
            &(APP_ID, HashMap::<&str, Variant>::new()),
        )
        .with_context(|| {
            format!("Introducing ttser to the portal; install {APP_ID}.desktop as docs/linux.md describes")
        })?;
        let options = HashMap::from([
            ("handle_token", Variant::from("create")),
            ("session_handle_token", Variant::from("ttser")),
        ]);
        let request: OwnedObjectPath = call(&connection, SHORTCUTS, "CreateSession", &(options,))
            .and_then(|reply| Ok(reply.body().deserialize()?))
            .context("This desktop's portal offers no global shortcuts")?;
        let session = created_session(&mut messages, request.as_str())?;
        Ok(Self {
            connection,
            messages,
            session,
        })
    }

    /// Asks for the key. The desktop may have to ask the user, so the answer can take any time.
    fn bind(&self) -> Result<OwnedObjectPath> {
        let shortcut = HashMap::from([
            ("description", Variant::from("Dyktuj, trzymając klawisz")),
            ("preferred_trigger", Variant::from(PREFERRED_TRIGGER)),
        ]);
        let options = HashMap::from([("handle_token", Variant::from("bind"))]);
        let reply = call(
            &self.connection,
            SHORTCUTS,
            "BindShortcuts",
            &(&self.session, vec![(SHORTCUT_ID, shortcut)], "", options),
        )
        .context("Requesting the push-to-talk key")?;
        Ok(reply.body().deserialize()?)
    }

    pub fn listen(mut self, mut submit: impl FnMut(Command), shutdown: &AtomicBool) -> Result<()> {
        let mut key = KeyState::default();
        let mut request = self.bind()?;
        while !shutdown.load(Ordering::Relaxed) {
            let Some(event) = next_event(&mut self.messages)? else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let (pressed, time) = match event {
                Event::Response {
                    request: answered,
                    code,
                    results,
                } if answered == request.as_str() => {
                    match code {
                        0 => announce(&triggers(&results)),
                        // Failing would make a supervised daemon ask again right away.
                        1 => {
                            eprintln!(
                                "Hotkey refused by the user; allow it in the desktop's shortcut settings and restart ttser"
                            );
                            return Ok(());
                        }
                        code => bail!("The desktop could not assign the push-to-talk key ({code})"),
                    }
                    continue;
                }
                Event::Response { .. } => continue,
                Event::Changed(trigger) => {
                    announce(&trigger);
                    continue;
                }
                Event::Key { pressed, time } => (pressed, time),
                Event::Lost => {
                    eprintln!("Hotkey lost: the desktop portal ended the session; asking again");
                    // The release of a key held now would go unnoticed.
                    if let Some(command) = key.report(false, |_| "portal session ended".to_owned())
                    {
                        submit(command);
                    }
                    self = Self::new()?;
                    request = self.bind()?;
                    continue;
                }
            };
            if let Some(command) = key.report(pressed, |_| format!("portal_time={time}")) {
                submit(command);
            }
        }
        Ok(())
    }
}

fn announce(trigger: &str) {
    if trigger.is_empty() {
        eprintln!("Hotkey has no key; assign one in the desktop's shortcut settings");
    } else {
        eprintln!("Hotkey ready: {trigger}; assigned by the desktop");
    }
}

fn call<B>(connection: &Connection, interface: &str, method: &str, body: &B) -> Result<Message>
where
    B: serde::Serialize + zbus::DynamicType,
{
    Ok(block_on(connection.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some(interface),
        method,
        body,
    ))?)
}

/// Signals of the portal are sent to this connection alone, except for those everybody gets.
async fn watch_portal(connection: &Connection) -> Result<()> {
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    for rule in [
        format!("type='signal',sender='{PORTAL}'"),
        format!(
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{PORTAL}'"
        ),
    ] {
        bus.add_match_rule(rule.as_str().try_into()?).await?;
    }
    Ok(())
}

fn created_session(messages: &mut MessageStream, request: &str) -> Result<OwnedObjectPath> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match next_event(messages)? {
            Some(Event::Response {
                request: answered,
                code,
                results,
            }) if answered == request => {
                let session = results
                    .get("session_handle")
                    .and_then(|session| <&str>::try_from(session).ok());
                return match (code, session) {
                    (0, Some(session)) => Ok(OwnedObjectPath::try_from(session)?),
                    _ => bail!("The desktop refused a global shortcuts session ({code})"),
                };
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
    bail!("The desktop portal did not answer")
}

fn next_event(messages: &mut MessageStream) -> Result<Option<Event>> {
    // zbus reads the socket on a thread of its own, so this only looks at what has arrived.
    while let Some(message) = futures_lite::future::block_on(poll_once(messages.next())) {
        let message = message.context("D-Bus connection ended")??;
        if let Some(event) = parse(&message)? {
            return Ok(Some(event));
        }
    }
    Ok(None)
}

fn parse(message: &Message) -> Result<Option<Event>> {
    let header = message.header();
    let (Some(interface), Some(member)) = (header.interface(), header.member()) else {
        return Ok(None);
    };
    Ok(match (interface.as_str(), member.as_str()) {
        ("org.freedesktop.portal.Request", "Response") => {
            let (code, results) = message.body().deserialize()?;
            let request = header.path().context("Response without a path")?;
            Some(Event::Response {
                request: request.to_string(),
                code,
                results,
            })
        }
        (SHORTCUTS, signal @ ("Activated" | "Deactivated")) => {
            let (_, id, time, _): (OwnedObjectPath, String, u64, Properties) =
                message.body().deserialize()?;
            (id == SHORTCUT_ID).then_some(Event::Key {
                pressed: signal == "Activated",
                time,
            })
        }
        (SHORTCUTS, "ShortcutsChanged") => {
            let (_, shortcuts): (OwnedObjectPath, Vec<(String, Properties)>) =
                message.body().deserialize()?;
            Some(Event::Changed(trigger(&shortcuts)))
        }
        ("org.freedesktop.portal.Session", "Closed") => Some(Event::Lost),
        ("org.freedesktop.DBus", "NameOwnerChanged") => {
            let (_, _, new_owner): (String, String, String) = message.body().deserialize()?;
            new_owner.is_empty().then_some(Event::Lost)
        }
        _ => None,
    })
}

fn triggers(results: &Properties) -> String {
    results
        .get("shortcuts")
        .and_then(|shortcuts| shortcuts.try_clone().ok())
        .and_then(|shortcuts| shortcuts.try_into().ok())
        .map(|shortcuts: Vec<(String, Properties)>| trigger(&shortcuts))
        .unwrap_or_default()
}

/// What the user has to press, as the desktop describes it.
fn trigger(shortcuts: &[(String, Properties)]) -> String {
    shortcuts
        .iter()
        .find(|(id, _)| id == SHORTCUT_ID)
        .and_then(|(_, properties)| properties.get("trigger_description"))
        .and_then(|trigger| <&str>::try_from(trigger).ok())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
#[path = "shortcut_tests.rs"]
mod tests;
