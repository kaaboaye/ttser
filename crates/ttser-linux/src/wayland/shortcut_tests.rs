//! Runs against a portal of its own: dbus-run-session -- cargo test -p ttser-linux shortcut -- --ignored --test-threads=1
use super::*;
use std::sync::{Arc, Mutex, mpsc};
use zbus::{ObjectPath, interface, message::Header};

const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Log {
    registered: Vec<String>,
    /// Who bound which shortcut with which preferred trigger.
    bound: Vec<(String, String, String)>,
}

struct Registry(Arc<Mutex<Log>>);

#[interface(name = "org.freedesktop.host.portal.Registry")]
impl Registry {
    fn register(&self, app_id: String, _options: Properties) {
        self.0.lock().unwrap().registered.push(app_id);
    }
}

struct GlobalShortcuts {
    log: Arc<Mutex<Log>>,
    answer: u32,
}

/// The portal tells only the caller about its request.
async fn respond(
    connection: &Connection,
    header: &Header<'_>,
    token: &str,
    code: u32,
    results: HashMap<&str, Variant<'_>>,
) -> OwnedObjectPath {
    let caller = header.sender().unwrap();
    let request = format!(
        "{PORTAL_PATH}/request/{}/{token}",
        caller.trim_start_matches(':').replace('.', "_")
    );
    connection
        .emit_signal(
            Some(caller),
            request.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(code, results),
        )
        .await
        .unwrap();
    OwnedObjectPath::try_from(request).unwrap()
}

#[interface(name = "org.freedesktop.portal.GlobalShortcuts")]
impl GlobalShortcuts {
    async fn create_session(
        &self,
        options: Properties,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        let token = <&str>::try_from(&options["handle_token"]).unwrap();
        let results = HashMap::from([("session_handle", Variant::from(SESSION))]);
        respond(connection, &header, token, 0, results).await
    }

    async fn bind_shortcuts(
        &self,
        session: OwnedObjectPath,
        shortcuts: Vec<(String, Properties)>,
        _parent: String,
        options: Properties,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        assert_eq!(session.as_str(), SESSION);
        let token = <&str>::try_from(&options["handle_token"]).unwrap();
        let request = respond(connection, &header, token, self.answer, HashMap::new()).await;
        let (id, properties) = &shortcuts[0];
        let trigger = <&str>::try_from(&properties["preferred_trigger"]).unwrap();
        self.log.lock().unwrap().bound.push((
            header.sender().unwrap().to_string(),
            id.clone(),
            trigger.to_owned(),
        ));
        request
    }
}

const SESSION: &str = "/org/freedesktop/portal/desktop/session/test/ttser";

struct Portal {
    connection: Connection,
    log: Arc<Mutex<Log>>,
}

impl Portal {
    fn start(answer: u32) -> Self {
        let log = Arc::new(Mutex::new(Log::default()));
        let shortcuts = GlobalShortcuts {
            log: log.clone(),
            answer,
        };
        let connection = block_on(async {
            zbus::connection::Builder::session()
                .serve_at(PORTAL_PATH, Registry(log.clone()))
                .serve_at(PORTAL_PATH, shortcuts)
                .name(PORTAL)
                .build()
                .await
        })
        .expect("a private session bus (dbus-run-session)");
        Self { connection, log }
    }

    fn wait_for_binding(&self) -> (String, String, String) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(bound) = self.log.lock().unwrap().bound.last() {
                return bound.clone();
            }
            assert!(Instant::now() < deadline, "The key was not requested");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn key(&self, to: &str, signal: &str, id: &str) {
        let session = ObjectPath::try_from(SESSION).unwrap();
        let options = HashMap::<&str, Variant>::new();
        block_on(self.connection.emit_signal(
            Some(to),
            PORTAL_PATH,
            SHORTCUTS,
            signal,
            &(session, id, 1u64, options),
        ))
        .unwrap();
    }

    fn stop(self) {
        block_on(self.connection.close()).unwrap();
    }
}

struct Listener {
    commands: mpsc::Receiver<Command>,
    shutdown: Arc<AtomicBool>,
    thread: thread::JoinHandle<Result<()>>,
}

impl Listener {
    fn start() -> Self {
        let shortcut = Shortcut::new().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, commands) = mpsc::channel();
        let stopped = shutdown.clone();
        let thread = thread::spawn(move || {
            shortcut.listen(|command| sender.send(command).unwrap(), &stopped)
        });
        Self {
            commands,
            shutdown,
            thread,
        }
    }

    fn expect(&self, expected: &str) {
        let command = self.commands.recv_timeout(PATIENCE).expect(expected);
        assert_eq!(format!("{command:?}"), expected);
    }

    fn stop(self) -> Result<()> {
        self.shutdown.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}

#[test]
#[ignore = "requires a private session bus"]
fn holds_arrive_in_order_and_other_shortcuts_are_ignored() {
    let portal = Portal::start(0);
    let listener = Listener::start();
    let (caller, id, trigger) = portal.wait_for_binding();
    assert_eq!(
        (id.as_str(), trigger.as_str()),
        (SHORTCUT_ID, "Scroll_Lock")
    );
    assert_eq!(portal.log.lock().unwrap().registered, [APP_ID]);
    for _ in 0..20 {
        portal.key(&caller, "Activated", SHORTCUT_ID);
        portal.key(&caller, "Activated", "another");
        portal.key(&caller, "Deactivated", "another");
        portal.key(&caller, "Deactivated", SHORTCUT_ID);
    }
    for _ in 0..20 {
        listener.expect("Start");
        listener.expect("Stop");
    }
    listener.stop().unwrap();
}

#[test]
#[ignore = "requires a private session bus"]
fn a_restarted_portal_releases_the_key_and_is_asked_again() {
    let portal = Portal::start(0);
    let listener = Listener::start();
    let (caller, ..) = portal.wait_for_binding();
    portal.key(&caller, "Activated", SHORTCUT_ID);
    listener.expect("Start");
    // The next portal owns the name before the first one is gone, like an activated service.
    let next = thread::spawn(|| {
        loop {
            let owned = block_on(async {
                let connection = Connection::session().await.unwrap();
                let bus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
                bus.name_has_owner(PORTAL.try_into().unwrap())
                    .await
                    .unwrap()
            });
            if !owned {
                return Portal::start(0);
            }
        }
    });
    portal.stop();
    let portal = next.join().unwrap();
    listener.expect("Stop");
    let (caller, ..) = portal.wait_for_binding();
    portal.key(&caller, "Activated", SHORTCUT_ID);
    listener.expect("Start");
    portal.key(&caller, "Deactivated", SHORTCUT_ID);
    listener.expect("Stop");
    listener.stop().unwrap();
}

#[test]
#[ignore = "requires a private session bus"]
fn a_refusal_ends_listening_without_failing_the_daemon() {
    let portal = Portal::start(1);
    let listener = Listener::start();
    portal.wait_for_binding();
    listener.thread.join().unwrap().unwrap();
    assert!(listener.commands.try_recv().is_err());
}

#[test]
#[ignore = "requires a private session bus"]
fn other_failures_stop_the_daemon_for_its_supervisor() {
    let portal = Portal::start(2);
    let listener = Listener::start();
    portal.wait_for_binding();
    assert!(listener.thread.join().unwrap().is_err());
}

#[test]
#[ignore = "requires a private session bus"]
fn a_desktop_without_the_portal_is_named_in_the_error() {
    let log = Arc::new(Mutex::new(Log::default()));
    let _portal = block_on(async {
        zbus::connection::Builder::session()
            .serve_at(PORTAL_PATH, Registry(log))
            .name(PORTAL)
            .build()
            .await
    })
    .unwrap();
    let error = Shortcut::new().err().unwrap();
    assert!(
        format!("{error:#}").contains("offers no global shortcuts"),
        "{error:#}"
    );
}
