//! The part of i3's IPC protocol that ri3 needs to return to the dictation destination.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

const MAGIC: &[u8] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_TREE: u32 = 4;

pub(super) struct I3(UnixStream);

impl I3 {
    pub(super) fn connect() -> Result<Self> {
        let path = std::env::var_os("I3SOCK")
            .context("I3SOCK is unset; dictation on Wayland requires the ri3 window manager")?;
        Self::open(Path::new(&path))
    }

    fn open(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .with_context(|| format!("Connecting to the window manager at {}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self(stream))
    }

    fn request(&mut self, kind: u32, payload: &str) -> Result<Value> {
        let mut message = MAGIC.to_vec();
        message.extend(u32::try_from(payload.len())?.to_ne_bytes());
        message.extend(kind.to_ne_bytes());
        message.extend(payload.as_bytes());
        self.0.write_all(&message)?;
        let mut header = [0; 14];
        self.0
            .read_exact(&mut header)
            .context("Window manager did not answer")?;
        let number = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
        ensure!(
            &header[..6] == MAGIC && number(10) == kind,
            "Unexpected answer from the window manager"
        );
        let mut reply = vec![0; usize::try_from(number(6))?];
        self.0.read_exact(&mut reply)?;
        Ok(serde_json::from_slice(&reply)?)
    }

    pub(super) fn focused_window(&mut self) -> Result<i64> {
        focused_window(&self.request(GET_TREE, "")?)
            .context("Focus a destination field before reviewing dictation")
    }

    pub(super) fn focus(&mut self, window: i64) -> Result<()> {
        ensure!(
            contains(&self.request(GET_TREE, "")?, window),
            "Dictation destination was closed"
        );
        self.request(RUN_COMMAND, &format!("[con_id={window}] focus"))?;
        ensure!(
            focused_window(&self.request(GET_TREE, "")?) == Some(window),
            "Dictation destination did not regain focus"
        );
        Ok(())
    }
}

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    ["nodes", "floating_nodes"]
        .into_iter()
        .filter_map(|key| node[key].as_array())
        .flatten()
}

/// Workspaces and split containers can have the focus too, but take no text.
fn focused_window(node: &Value) -> Option<i64> {
    let is_window = node["app_id"].is_string() || node["window"].is_number();
    if is_window && node["focused"] == true {
        return node["id"].as_i64();
    }
    children(node).find_map(focused_window)
}

fn contains(node: &Value, id: i64) -> bool {
    node["id"] == id || children(node).any(|child| contains(child, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{os::unix::net::UnixListener, thread};

    fn tree(focused: i64) -> Value {
        let window = |id: i64, kind: Value| {
            let mut node =
                json!({"id": id, "focused": id == focused, "nodes": [], "floating_nodes": []});
            node.as_object_mut()
                .unwrap()
                .extend(kind.as_object().unwrap().clone());
            node
        };
        json!({"id": 1, "focused": false, "nodes": [{
            "id": 2, "focused": focused == 2, "window": null, "app_id": null,
            "nodes": [window(3, json!({"window": null, "app_id": "foot"}))],
            "floating_nodes": [{"id": 4, "focused": false, "nodes": [
                window(5, json!({"window": 4194307, "app_id": null})),
            ]}],
        }]})
    }

    #[test]
    fn finds_wayland_x11_and_floating_windows_but_not_empty_workspaces() {
        assert_eq!(focused_window(&tree(3)), Some(3));
        assert_eq!(focused_window(&tree(5)), Some(5));
        assert_eq!(focused_window(&tree(2)), None);
        assert!(contains(&tree(2), 5));
        assert!(!contains(&tree(2), 6));
    }

    /// Answers each request with the next reply, and returns what it was asked.
    fn window_manager(replies: Vec<Value>) -> (I3, thread::JoinHandle<Vec<(u32, String)>>) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("i3.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            replies
                .into_iter()
                .map(|reply| {
                    let mut header = [0; 14];
                    stream.read_exact(&mut header).unwrap();
                    let [length, kind] = [6, 10]
                        .map(|at| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap()));
                    let mut payload = vec![0; length as usize];
                    stream.read_exact(&mut payload).unwrap();
                    let body = reply.to_string();
                    header[6..10].copy_from_slice(&(body.len() as u32).to_ne_bytes());
                    stream.write_all(&header).unwrap();
                    stream.write_all(body.as_bytes()).unwrap();
                    (kind, String::from_utf8(payload).unwrap())
                })
                .collect()
        });
        (I3::open(&path).unwrap(), server)
    }

    #[test]
    fn returns_to_the_destination() {
        let success = json!([{"success": true}]);
        let (mut i3, server) = window_manager(vec![tree(5), tree(5), success, tree(3)]);
        assert_eq!(i3.focused_window().unwrap(), 5);
        i3.focus(3).unwrap();
        assert_eq!(
            server.join().unwrap()[2],
            (RUN_COMMAND, "[con_id=3] focus".to_owned())
        );
    }

    #[test]
    fn never_settles_for_another_window() {
        let (mut i3, server) = window_manager(vec![tree(5)]);
        let error = i3.focus(9).unwrap_err();
        assert!(error.to_string().contains("was closed"));
        assert_eq!(server.join().unwrap().len(), 1);

        let success = json!([{"success": true}]);
        let (mut i3, _server) = window_manager(vec![tree(5), success, tree(5)]);
        let error = i3.focus(3).unwrap_err();
        assert!(error.to_string().contains("did not regain focus"));
    }
}
