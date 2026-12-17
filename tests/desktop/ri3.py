"""Review and insertion on an isolated headless ri3: python3 tests/desktop/ri3.py --ri3 /path/to/ri3/target/debug."""
import argparse
import json
import os
import selectors
import shutil
import subprocess
import sys
import tempfile
import socket
import time
import urllib.request
from pathlib import Path

from common import REPO, command, stop_process, wait_for

EXAMPLES = REPO / "target/debug/examples"
DIALOG = "io.github.kaaboaye.ttser"
KEYS = {
    "BackSpace": "14", "Return": "28", "KP_Enter": "96", "Escape": "1", "space": "57",
    "ctrl+a": "+29 30 -29", "ctrl+c": "+29 46 -29", "ctrl+End": "+29 107 -29",
    "ctrl+Tab": "+29 15 -29", "shift+Return": "+42 28 -42", "x": "45", "y": "21", "Scroll_Lock": "70",
}


def start_ri3(binaries, root, extra_config="", bus="unix:path=/nonexistent"):
    """Starts ri3 without access to the user's display, settings or session bus."""
    config = root / "ri3.config"
    config.write_text("font pango:monospace 10\nfocus_follows_mouse no\n" + extra_config)
    private = {
        **{name: value for name, value in os.environ.items()
           if name not in ("DISPLAY", "WAYLAND_DISPLAY", "I3SOCK", "RI3SOCK", "XAUTHORITY", "WAYLAND_SOCKET")},
        "XDG_RUNTIME_DIR": str(root), "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_STATE_HOME": str(root / "state"), "XDG_DATA_HOME": str(root / "data"), "GSETTINGS_BACKEND": "memory",
        "GSK_RENDERER": "cairo",
        "DBUS_SESSION_BUS_ADDRESS": bus,
        "LANG": "C.UTF-8",
    }
    log = (root / "ri3.log").open("w")
    environment = root / "environment"
    process = subprocess.Popen(
        [str(binaries / "ri3"), "--backend", "headless", "--headless-outputs", "1280x720", "-c", str(config),
         "--exec", f"env -0 > {environment}.tmp && mv {environment}.tmp {environment}"],
        env=private, stdout=log, stderr=log,
    )
    wait_for(lambda: environment.exists() or process.poll() is not None)
    assert process.poll() is None, (root / "ri3.log").read_text()
    env = dict(item.split("=", 1) for item in environment.read_text().split("\0") if "=" in item)
    assert env["XDG_RUNTIME_DIR"] == str(root), "Must not use the user's session"
    # Only the isolated desktop is reachable from here on.
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "I3SOCK", "RI3SOCK"):
        os.environ.pop(name, None)
    os.environ.update(env)
    os.environ["PATH"] = f"{binaries}:{os.environ['PATH']}"
    return process


class Keyboard:
    """What the user types, by key name or text of the characters in KEYS."""

    def __init__(self):
        self.process = subprocess.Popen([str(EXAMPLES / "wayland_keys")], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def send(self, codes):
        self.process.stdin.write(codes + "\n")
        self.process.stdin.flush()
        assert self.process.stdout.readline() == "done\n"

    def press(self, *names):
        for name in names:
            self.send(KEYS[name])


def ri3_msg(*args):
    return json.loads(command("ri3-msg", *args))


def open_review():
    return window(lambda w: w.get("app_id") == DIALOG and w["focused"])


def windows(node=None, floating=False):
    node = node or ri3_msg("-t", "get_tree")
    if node.get("app_id") or node.get("window"):
        yield {**node, "floats": floating}
    for child in node.get("nodes", []):
        yield from windows(child, floating)
    for child in node.get("floating_nodes", []):
        yield from windows(child, True)


def window(predicate):
    return next((w for w in windows() if predicate(w)), None)


def focus(con):
    ri3_msg(f"[con_id={con}] focus")
    wait_for(lambda: window(lambda w: w["focused"] and w["id"] == con))


def copy(name, content, target="text/plain;charset=utf-8"):
    subprocess.run(
        ["wl-copy", *(["--primary"] if name == "primary" else []), "--type", target], input=content, check=True,
        timeout=5, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )


def pasted(name="clipboard", target="text/plain;charset=utf-8"):
    result = subprocess.run(
        ["wl-paste", "--no-newline", *(["--primary"] if name == "primary" else []), "--type", target],
        capture_output=True, timeout=5,
    )
    return result.stdout if result.returncode == 0 else None


class Review:
    """The production backend, kept alive over several dictations like the daemon's."""

    def __init__(self, root, log):
        # The product must work without an interpreter or helper executable on PATH.
        self.process = subprocess.Popen(
            [str(EXAMPLES / "review_text")], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log,
            env={**os.environ, "PATH": str(root / "no-executables"), "G_DEBUG": "fatal-criticals"},
        )

    def open(self, text):
        payload = text.encode()
        self.process.stdin.write(len(payload).to_bytes(8, "big") + payload)
        self.process.stdin.flush()
        opened = wait_for(open_review, timeout=10)
        # GTK 4 announces its fixed size with the first picture.
        return wait_for(lambda: window(lambda w: w["id"] == opened["id"] and w["floats"]), timeout=3)

    def result(self):
        with selectors.DefaultSelector() as ready:
            ready.register(self.process.stdout, selectors.EVENT_READ)
            assert ready.select(timeout=15), "No result"
        return self.process.stdout.readline().decode().strip()


class Desktop:
    def __init__(self, root, log):
        self.root, self.log, self.processes = root, log, []
        self.keyboard = Keyboard()
        self.processes.append(self.keyboard.process)
        self.review = None

    def spawn(self, args, **kwargs):
        process = subprocess.Popen(args, stdout=self.log, stderr=self.log, **kwargs)
        self.processes.append(process)
        return process

    def backend(self):
        if self.review is None:
            self.review = Review(self.root, self.log)
            self.processes.append(self.review.process)
        return self.review

    def stop(self):
        for process in reversed(self.processes):
            stop_process(process)


class Field:
    """A GTK text view, on Wayland (text-input) or X11 (Xwayland, which has none)."""

    def __init__(self, desktop, backend):
        self.desktop, self.data = desktop, desktop.root / f"received-{backend}.json"
        before = {w["id"] for w in windows()}
        desktop.spawn(
            [sys.executable, str(Path(__file__).with_name("review.py")), "--receiver", str(self.data)],
            env={**os.environ, "GDK_BACKEND": backend},
        )
        self.con = wait_for(lambda: window(lambda w: w["id"] not in before))["id"]
        wait_for(self.data.exists)

    def state(self):
        return json.loads(self.data.read_text())

    def clear(self):
        focus(self.con)
        self.desktop.keyboard.press("ctrl+a", "BackSpace")
        try:
            wait_for(lambda: self.state()["text"] == "", timeout=5)
        except TimeoutError:
            shot = REPO / "target/desktop-tests" / f"stuck-{os.getpid()}.png"
            shot.parent.mkdir(parents=True, exist_ok=True)
            command("grim", str(shot))
            focused = window(lambda w: w["focused"])
            raise AssertionError(f"Field not cleared: {self.state()!r:.80}, focus={focused and focused['id']}, field={self.con}, {shot}")


def check_field(desktop, backend, primary):
    keyboard, field = desktop.keyboard, Field(desktop, backend)
    delay = field.data.with_suffix(".delay")
    cases = [
        "unchanged", "multiline", "long", "delayed", "reverted", "button", "keypad", "copy", "copy-cancel", "cancel",
        "close", "image", "empty-clipboard", "x11-clipboard", "background-reader", "empty", "shutdown",
        "destination-closed",
    ]
    for case in cases:
        field.clear()
        delay.unlink(missing_ok=True)
        clipboard = ("text/plain;charset=utf-8", b"original clipboard")
        if case == "image":
            clipboard = ("image/png", bytes(range(256)) * 1000)
        if case == "x11-clipboard":
            subprocess.run(["xclip", "-selection", "clipboard"], input=clipboard[1], check=True, timeout=5,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            wait_for(lambda: pasted() == clipboard[1])
        elif case == "empty-clipboard":
            command("wl-copy", "--clear")
        else:
            copy("clipboard", clipboard[1], clipboard[0])
        if primary:
            copy("primary", b"original primary")
        if case == "delayed":
            delay.touch()
        watcher = None
        if case == "background-reader":
            seen = desktop.root / "seen"
            seen.unlink(missing_ok=True)
            watcher = desktop.spawn(["wl-paste", "--watch", "sh", "-c", f"cat >> {seen}"])
            wait_for(seen.exists)
        # Line breaks keep GTK's Wayland field on the clipboard path, where these cases matter.
        original = "Zażółć gęślą 🐢"
        if case in ("image", "empty-clipboard", "x11-clipboard", "background-reader", "delayed"):
            original += "\nkolejny wiersz"
        elif case == "long":
            original = "Żółw 🐢 " * 12000
        review = desktop.backend()
        dialog = review.open(original)
        assert (dialog["window_rect"]["width"], dialog["window_rect"]["height"]) == (620, 240), dialog["window_rect"]
        expected, outcome = original, "inserted"
        if case == "multiline":
            keyboard.press("ctrl+End", "shift+Return", "x")
            expected += "\nx"
        elif case == "reverted":
            keyboard.press("ctrl+End", "x", "BackSpace")
        elif case == "empty":
            keyboard.press("ctrl+a", "BackSpace")
            expected = ""
        elif case in ("copy", "copy-cancel"):
            keyboard.press("ctrl+a", "ctrl+c")
            clipboard = (clipboard[0], original.encode())
        if case in ("cancel", "copy-cancel"):
            keyboard.press("x", "Escape")
            expected, outcome = "", "cancelled"
        elif case == "close":
            ri3_msg(f"[con_id={dialog['id']}] kill")
            expected, outcome = "", "cancelled"
        elif case == "shutdown":
            review.process.terminate()
            expected, outcome = "", "cancelled"
        elif case == "button":
            keyboard.press("ctrl+Tab", "space")
        else:
            if case == "destination-closed":
                ri3_msg(f"[con_id={field.con}] kill")
                wait_for(lambda: not window(lambda w: w["id"] == field.con))
            code = KEYS["KP_Enter" if case == "keypad" else "Return"]
            keyboard.send(f"+{code}")
            time.sleep(0.85 if case == "unchanged" else 0.15)
            if case != "destination-closed":
                assert field.state()["text"] == "", "Must wait for Enter release"
            keyboard.send(f"-{code}")
        if case == "destination-closed":
            assert review.process.wait(timeout=10) != 0, "Closed destination must fail insertion"
            desktop.review = None
            print(f"PASS: {backend} {case}", flush=True)
            continue
        result = review.result()
        assert result == outcome, (case, result)
        wait_for(lambda: field.state()["text"] == expected, timeout=5)
        assert field.state()["enters"] == 0, "Enter leaked into destination"
        assert not window(lambda w: w.get("app_id") == DIALOG), "Review window must close"
        assert window(lambda w: w["focused"])["id"] == field.con
        if case == "empty-clipboard":
            assert pasted() is None, "Clipboard must be empty again"
        else:
            assert pasted(target=clipboard[0]) == clipboard[1], case
        if primary:
            assert pasted("primary") == b"original primary"
        if watcher:
            stop_process(watcher)
        if case == "shutdown":
            assert review.process.wait(timeout=5) == 0
            desktop.review = None
        # The user's keyboard must be as it was, including after the paste keystroke.
        keyboard.press("x", "y")
        wait_for(lambda: field.state()["text"] == expected + "xy", timeout=5)
        print(f"PASS: {backend} {case}", flush=True)


def check_terminal(desktop):
    texts = {
        "plain": "Zażółć gęślą 🐢",
        "lines": "first; echo no\nsecond",
        "long": "Żółw 🐢 " * 2000,
    }
    (desktop.root / "cases.json").write_text(json.dumps([{"name": name} for name in texts]))
    desktop.spawn(
        ["foot", "--config", "/dev/null", "--override", "bell.urgent=no", sys.executable,
         str(Path(__file__).with_name("receiver.py")), str(desktop.root)],
    )
    con = wait_for(lambda: window(lambda w: w.get("app_id") == "foot"))["id"]
    for name, text in texts.items():
        wait_for((desktop.root / f"{name}.ready").exists)
        focus(con)
        copy("clipboard", b"original clipboard")
        review = desktop.backend()
        review.open(text)
        desktop.keyboard.press("Return")
        assert review.result() == "inserted"
        (desktop.root / f"{name}.sent").touch()
        received = wait_for(lambda: (desktop.root / f"{name}.received").exists()
                            and (desktop.root / f"{name}.received").read_bytes())
        # The brackets keep a shell from running the lines.
        assert received == b"\x1b[200~" + text.encode() + b"\x1b[201~", (name, received[:200])
        assert pasted() == b"original clipboard"
        print(f"PASS: terminal {name}", flush=True)
    (desktop.root / "finish").touch()


def check_browser(desktop):
    """Chromium decides by itself how it treats committed and pasted text."""
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    desktop.spawn(["chromedriver", f"--port={port}"])

    def request(method, path, data=None):
        body = json.dumps(data).encode() if data is not None else None
        req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body, method=method,
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=30) as response:
            return json.load(response)["value"]

    def ready():
        try:
            return request("GET", "/status")
        except OSError:
            return False
    wait_for(ready)
    options = {"binary": shutil.which("chromium"), "args": [
        f"--user-data-dir={desktop.root / 'browser'}", "--no-first-run", "--no-default-browser-check",
        "--disable-background-networking", "--ozone-platform=wayland"]}
    session = request("POST", "/session", {"capabilities": {"alwaysMatch": {
        "browserName": "chrome", "goog:chromeOptions": options}}})["sessionId"]
    route = f"/session/{session}"

    def script(code):
        return request("POST", f"{route}/execute/sync", {"script": code, "args": []})
    page = desktop.root / "page.html"
    page.write_text("""<!doctype html><meta charset="utf-8"><textarea id="edit"></textarea>
<div id="rich" contenteditable="true"></div><script>
document.addEventListener('keydown', event => {
    if (event.key === 'Enter') window.enters = (window.enters || 0) + 1;
    if (event.key === 'Insert' && window.busyMs) { const end = performance.now() + window.busyMs; while (performance.now() < end) {} }
});
</script>""")
    request("POST", f"{route}/url", {"url": page.as_uri()})
    browser = wait_for(lambda: window(lambda w: w.get("app_id") == "chromium"))["id"]
    focus(browser)
    element = request("POST", f"{route}/element", {"using": "css selector", "value": "#edit"})
    request("POST", f"{route}/element/{element['element-6066-11e4-a52e-4f735466cecf']}/click", {})
    texts = {"commit": "Zażółć gęślą 🐢 ąę", "paste": "first line\nsecond line"}
    for (name, text), (field, read) in [
        *[(case, ("edit", "value")) for case in texts.items()],
        *[(case, ("rich", "innerText")) for case in texts.items()],
    ]:
        copy("clipboard", b"original clipboard")
        selection = ("e.setSelectionRange(7,7)" if field == "edit" else
                     "let r=document.createRange();r.setStart(e.firstChild,7);r.collapse(true);getSelection().removeAllRanges();getSelection().addRange(r)")
        script(f"const e=document.getElementById('{field}');e.{read}='BEFORE[]AFTER';e.focus();{selection};"
               f"window.busyMs={900 if field == 'rich' and name == 'paste' else 0};window.enters=0")
        helper = subprocess.Popen([str(EXAMPLES / "insert_text")], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=desktop.log)
        desktop.processes.append(helper)
        helper.stdin.write(text.encode())
        helper.stdin.close()
        assert helper.stdout.readline().startswith(b"inserted"), helper.wait(timeout=10)
        expected = f"BEFORE[{text}]AFTER"
        assert script(f"return document.getElementById('{field}').{read}") == expected
        assert script("return window.enters") == 0, "A line break must not reach the page as Enter"
        assert pasted() == b"original clipboard"
        stop_process(helper)
        print(f"PASS: browser {field} {name}", flush=True)
    request("DELETE", route)


PARTS = {
    "terminal": ("", check_terminal),
    "browser": ("", check_browser),
    "wayland": ("", lambda desktop: check_field(desktop, "wayland", primary=True)),
    "x11": ("", lambda desktop: check_field(desktop, "x11", primary=True)),
    # What a desktop without middle click paste sets.
    "terminal-no-primary": ("primary_selection disabled\n", check_terminal),
    "wayland-no-primary": ("primary_selection disabled\n", lambda desktop: check_field(desktop, "wayland", primary=False)),
    "x11-no-primary": ("primary_selection disabled\n", lambda desktop: check_field(desktop, "x11", primary=False)),
}


def run_part(name, binaries):
    config, check = PARTS[name]
    # Socket paths are short, so this cannot live under target/.
    with tempfile.TemporaryDirectory(prefix="ttser-ri3-") as directory:
        root = Path(directory)
        log = (root / "processes.log").open("w")
        ri3 = start_ri3(binaries, root, config)
        desktop = Desktop(root, log)
        try:
            check(desktop)
        except BaseException:
            print((root / "processes.log").read_text()[-6000:], file=sys.stderr)
            print((root / "ri3.log").read_text()[-3000:], file=sys.stderr)
            raise
        finally:
            desktop.stop()
            stop_process(ri3)
            log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ri3", type=Path, required=True, help="directory with ri3's binaries")
    parser.add_argument("--part", choices=PARTS, help="only this part, in this process")
    args = parser.parse_args()
    for tool in ("wl-copy", "wl-paste", "xclip", "foot", "Xwayland"):
        assert shutil.which(tool), f"Missing test dependency: {tool}"
    binaries = args.ri3.resolve()
    if args.part:
        return run_part(args.part, binaries)
    # Each part has a desktop of its own, so they can share the time.
    parts = {
        name: subprocess.Popen([sys.executable, __file__, "--ri3", str(binaries), "--part", name],
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        for name in PARTS
    }
    failed = []
    for name, process in parts.items():
        output, _ = process.communicate()
        print(f"== {name}\n{output}", flush=True)
        if process.returncode != 0:
            failed.append(name)
    assert not failed, f"Failed: {failed}"


if __name__ == "__main__":
    main()
