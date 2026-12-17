"""Push-to-talk to inserted text on an isolated ri3, through the real desktop portal, audio input and recognizer."""
import argparse
import json
import os
import shutil
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from common import REPO, command, stop_process, wait_for
from ri3 import DIALOG, KEYS, Desktop, Field, focus, open_review, ri3_msg, start_ri3

PORTAL = "/usr/lib/xdg-desktop-portal"


def install_portal(root, source, binary):
    """xdg-desktop-portal with nothing but ri3's backend, started by D-Bus on demand like the
    user's, and ttser installed as docs/linux.md says."""
    portals, config = root / "portals", root / "config/xdg-desktop-portal"
    applications, services = root / "data/applications", root / "services"
    for directory in (portals, config, applications, services):
        directory.mkdir(parents=True, exist_ok=True)
    shutil.copy(source / "contrib/ri3.portal", portals)
    shutil.copy(source / "contrib/ri3-portals.conf", config)
    desktop_file = (REPO / f"contrib/{DIALOG}.desktop").read_text()
    (applications / f"{DIALOG}.desktop").write_text(desktop_file.replace("Exec=ttser", f"Exec={binary}"))
    # Like a user service, the portal does not see ~/.local/bin.
    env = {name: os.environ[name] for name in (
        "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CURRENT_DESKTOP", "WAYLAND_DISPLAY")}
    env.update(XDG_DESKTOP_PORTAL_DIR=str(portals), PATH="/usr/local/bin:/usr/bin")
    assignments = " ".join(f"{name}={value}" for name, value in env.items())
    (services / "org.freedesktop.portal.Desktop.service").write_text(
        f"[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nExec=/usr/bin/env {assignments} {PORTAL}\n")
    command("gdbus", "call", "--session", "--dest", "org.freedesktop.DBus", "--object-path", "/org/freedesktop/DBus",
            "--method", "org.freedesktop.DBus.ReloadConfig")


def portal_pid():
    """The portal D-Bus started, if it runs."""
    result = subprocess.run(
        ["gdbus", "call", "--session", "--dest", "org.freedesktop.DBus", "--object-path", "/org/freedesktop/DBus",
         "--method", "org.freedesktop.DBus.GetConnectionUnixProcessID", "org.freedesktop.portal.Desktop"],
        capture_output=True, text=True, timeout=5,
    )
    return int(result.stdout.strip("()\n, ").split()[-1]) if result.returncode == 0 else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ri3", type=Path, required=True, help="directory with ri3's binaries")
    parser.add_argument("--ri3-source", type=Path, required=True, help="ri3's repository, for its portal files")
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/ttser")
    parser.add_argument("--wav", type=Path, required=True)
    parser.add_argument("--model", type=Path, default=Path.home() / ".local/share/whisper/ggml-large-v3-turbo.bin")
    parser.add_argument("--contains", default="ask not what your country can do for you")
    args = parser.parse_args()
    for path in (args.binary, args.wav, args.model):
        assert path.is_file(), path
    audio = os.environ.get("PULSE_SERVER", f"unix:{os.environ['XDG_RUNTIME_DIR']}/pulse/native")
    with tempfile.TemporaryDirectory(prefix="ttser-ri3-") as directory:
        root = Path(directory)
        log = (root / "processes.log").open("w")
        daemon_log = root / "daemon.log"
        bus_address = f"unix:path={root}/bus"
        # Only the test's own services: nothing installed on the host (gvfs, darkman, …) may start in here.
        bus_config = root / "bus.conf"
        bus_config.write_text(f"""<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>{bus_address}</listen><auth>EXTERNAL</auth>
<servicedir>{root}/services</servicedir>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy>
</busconfig>""")
        bus = subprocess.Popen(["dbus-daemon", f"--config-file={bus_config}", "--nofork", "--nopidfile"],
                               stdout=log, stderr=log)
        wait_for((root / "bus").exists)
        ri3 = start_ri3(args.ri3.resolve(), root, bus=bus_address)
        desktop, modules = Desktop(root, log), []
        try:
            os.environ["PULSE_SERVER"] = audio
            install_portal(root, args.ri3_source, args.binary.resolve())
            # Separate sinks prevent feedback tones from becoming microphone input.
            sinks = [f"ttser_ri3_{os.getpid()}_{name}" for name in ("input", "output")]
            for sink in sinks:
                modules.append(command("pactl", "load-module", "module-null-sink", f"sink_name={sink}").decode().strip())
            alsa = root / "asound.conf"
            alsa.write_text("pcm.default { type pulse }\n")
            config = root / "config.yaml"
            config.write_text(json.dumps({
                "model": str(args.model.resolve()), "languages": ["en"], "input_device": None,
                "socket": str(root / "control.sock"), "history_dir": str(root / "history"),
            }))
            cli = [str(args.binary.resolve()), "--config", str(config)]
            daemon = subprocess.Popen(
                [*cli, "serve"], stdout=subprocess.DEVNULL, stderr=daemon_log.open("w"),
                env={**os.environ, "ALSA_CONFIG_PATH": str(alsa), "PULSE_SOURCE": f"{sinks[0]}.monitor", "PULSE_SINK": sinks[1]},
            )
            desktop.processes.append(daemon)

            def status():
                assert daemon.poll() is None, daemon_log.read_text()
                try:
                    return command(*cli, "status").decode().strip()
                except subprocess.CalledProcessError:
                    return None

            def hold(seconds=0.5, play=None):
                before = daemon_log.read_text().count("Hotkey Stop:")
                desktop.keyboard.send(f"+{KEYS['Scroll_Lock']}")
                wait_for(lambda: status() == "recording", timeout=5)
                if play:
                    command("paplay", f"--device={sinks[0]}", str(play))
                time.sleep(seconds)
                desktop.keyboard.send(f"-{KEYS['Scroll_Lock']}")
                wait_for(lambda: daemon_log.read_text().count("Hotkey Stop:") == before + 1, timeout=5)

            # The desktop asks the user once; Enter counts only after a moment.
            wait_for(lambda: ri3_msg("-t", "shortcuts").get("question"), timeout=20)
            time.sleep(0.8)
            desktop.keyboard.press("Return")
            wait_for(lambda: "Hotkey ready: Scroll Lock" in daemon_log.read_text(), timeout=5)
            wait_for(lambda: status() == "idle", timeout=90)
            print("PASS: the user allows Scroll Lock", flush=True)

            field = Field(desktop, "wayland")
            focus(field.con)
            hold(play=args.wav)
            wait_for(open_review, timeout=90)
            time.sleep(0.2)
            desktop.keyboard.press("Return")
            wait_for(lambda: status() == "idle")
            text = wait_for(lambda: field.state()["text"], timeout=5)
            assert args.contains in text.lower(), text
            assert "status: inserted" in next((root / "history").iterdir()).joinpath("record.yaml").read_text()
            print(f"PASS: dictated {text!r}", flush=True)

            for index in range(5):
                hold(seconds=0.3)
                # Silence can come out as a short text, which is not what this checks.
                wait_for(lambda: open_review() or status() == "idle", timeout=90)
                while status() != "idle":
                    if open_review():
                        desktop.keyboard.press("Escape")
                    time.sleep(0.05)
            log_text = daemon_log.read_text()
            assert log_text.count("Hotkey Start:") == log_text.count("Hotkey Stop:") == 6
            print("PASS: consecutive holds", flush=True)

            # As `systemctl --user restart xdg-desktop-portal` does: ttser's next call starts it again.
            os.kill(portal_pid(), signal.SIGTERM)
            wait_for(lambda: daemon_log.read_text().count("Hotkey ready: Scroll Lock") == 2, timeout=10)
            hold(seconds=0.3)
            print("PASS: a restarted portal keeps the key", flush=True)

            command(*cli, "shutdown")
            assert daemon.wait(timeout=30) == 0
            assert not (root / "control.sock").exists()
            print("PASS: shutdown", flush=True)
        except BaseException:
            for name in ("daemon.log", "processes.log", "ri3.log"):
                print(f"== {name}\n{(root / name).read_text()[-4000:] if (root / name).exists() else ''}", flush=True)
            raise
        finally:
            desktop.stop()
            # D-Bus started it, so it would outlive the bus.
            if (pid := portal_pid()) is not None:
                os.kill(pid, signal.SIGTERM)
            for module in reversed(modules):
                command("pactl", "unload-module", module)
            stop_process(ri3)
            stop_process(bus)
            log.close()


if __name__ == "__main__":
    main()
