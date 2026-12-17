# Linux desktop integration

The setup below is for Linux with systemd user services and PipeWire with
WirePlumber, on X11 with i3 or on Wayland with [ri3](#ri3-wayland). See [build prerequisites and configuration](usage.md) first,
including GTK 4, the local model, and `~/.config/ttser/config.yaml`.
The X11 server must provide XTEST for paste keystrokes and X-Resource for
identifying the destination's clipboard requests.

Install the binary from the repository root:

```sh
cargo install --path crates/ttser --root ~/.local --locked
mkdir -p ~/.local/share/applications
sed "s|^Exec=ttser|Exec=$HOME/.local/bin/ttser|" contrib/io.github.kaaboaye.ttser.desktop \
  > ~/.local/share/applications/io.github.kaaboaye.ttser.desktop
```

The desktop file is what the desktop portal knows ttser by on ri3; it does not
appear in launchers. The portal ignores desktop files whose program is not in
its own `PATH`, which lacks `~/.local/bin`, hence the full path.

## Supervised startup

Starting `ttser serve` directly from i3 can fail during login if audio is not
ready yet. The daemon initializes its audio feedback before loading the model;
an ALSA initialization error ends the process and leaves the shortcut without a
running daemon. Use a systemd user service to order startup after the audio
services and retry if initialization still fails.

Create `~/.config/systemd/user/ttser.service`:

```sh
mkdir -p ~/.config/systemd/user
```

```ini
[Unit]
Description=Local push-to-talk dictation
Wants=pipewire.service pipewire-pulse.service wireplumber.service
After=pipewire.service pipewire-pulse.service wireplumber.service
StartLimitIntervalSec=0

[Service]
ExecStart=%h/.local/bin/ttser serve
Restart=on-failure
RestartSec=5
TimeoutStopSec=120
```

`%h` is the user's home directory. Startup ordering does not guarantee that
audio devices are already available, so failed starts are retried every five
seconds without a start-rate cutoff. Persistent errors remain visible in the
journal; stop the service while fixing them. A normal shutdown does not trigger
a restart.

Replace the previous dictation autostart and bindings in `~/.config/i3/config`
with:

```i3
exec --no-startup-id systemctl --user import-environment DISPLAY XAUTHORITY && systemctl --user start ttser.service
```

Remove both old Scroll Lock `bindsym` lines. The daemon now handles physical
press/release events directly and filters auto-repeat before sending commands.
Separate i3 `exec` processes can arrive out of order: a repeated start arriving
after stop can latch the trigger and silently reject the next real press.
The native handler preserves event order. `Hotkey Start/Stop` logs include X11
event timestamps and the number of repeats filtered during the hold.

The default keycode is 78, Scroll Lock on the usual X11 keymap. Check with
`xmodmap -pke | grep Scroll_Lock` and adjust `--hotkey-keycode` for another key.
The daemon reserves that key with any modifiers. An existing binding that owns
the same key causes an explicit startup error; reload i3 after removing it.
The `start`/`stop` CLI remains available for programmatic control and tests.
Use `serve --no-hotkey` to run without reserving a global key.

The i3 session imports its X11 environment before starting the service. Do not
enable the service at user-manager startup: it needs the logged-in graphical
session. This unit intentionally has no `[Install]` section. Remove the old
direct `ttser serve` autostart so only the service owns the daemon.

Stop any manually running daemon with `~/.local/bin/ttser shutdown` before the
first service start; a "Cannot reach" response is expected if no daemon is
running. Also stop the previous `whisper-server` when migrating to
ttser to avoid loading two copies of the model.

From a terminal in the X11 session, validate and activate the setup:

```sh
systemd-analyze --user verify ~/.config/systemd/user/ttser.service
i3 -C -c ~/.config/i3/config
systemctl --user daemon-reload
systemctl --user import-environment DISPLAY XAUTHORITY
i3-msg reload
systemctl --user start ttser.service
```

Reloading i3 updates the bindings but does not rerun `exec`, which is why the
initial service start is explicit. Future logins run it automatically. Builds
and tests do not install the service or change desktop configuration.

## Status and troubleshooting

Wait for model loading to finish, then check that the daemon reports `idle`:

```sh
~/.local/bin/ttser status
systemctl --user status ttser.service
journalctl --user -u ttser.service -b -n 100 --no-pager
```

Hold Scroll Lock to record and release it to transcribe. If the shortcut does
nothing, check the service and journal first. `Cannot reach ... control.sock`
means the client cannot contact the daemon. An ALSA error during startup points
to audio initialization; check `pipewire.service`, `pipewire-pulse.service`, and
`wireplumber.service` with `systemctl --user status`.

Service output goes to the journal, replacing the old `daemon.log` redirection.
Follow it with `journalctl --user -u ttser.service -f`. After changing the YAML
configuration or installing a new binary, restart the daemon:

```sh
systemctl --user restart ttser.service
```

For an intermittent missed press, inspect precise timestamps around the incident:

```sh
journalctl --user -u ttser.service -b --since '5 minutes ago' -o short-precise --no-pager
```

Every start/stop request has a `Control #N` identifier linking reception,
handling and completion. Handling includes the prior state, whether the trigger
was held, the selected action, and queue delay. `action=None` with `held: true`
means a repeated start was ignored; `action=Busy` means loading, transcription or
review was still in progress. The native hotkey sends one start per hold.
Check the order of starts and stops, especially after a completed dictation.
A missing `received` line points to the shortcut/client/socket path; a received
request without completion points to a blocked controller. Socket and response
timeouts are logged too. Successful status polling is omitted.

`Microphone opening/started` and `elapsed_ms` identify capture startup delays.
`Feedback queued` records the cue, unplayed samples replaced by it, the age of
the last output callback, and the latest output error. An old callback or samples
left over after a long pause can identify a stalled output stream. Queuing a cue
does not prove it was audible at the physical device. These diagnostics do not
include audio, transcript contents, or configuration secrets.

`Clipboard delivered` identifies the focused destination and its clipboard
requestor window. The X-Resource extension identifies their X11 client so
background readers cannot acknowledge delivery on behalf of the destination.
`Clipboard timeout` reports whether the destination acknowledged a text transfer
and how many transfers remain. `Clipboard pending` identifies their X11 windows,
property and target atoms, and incremental-transfer offsets without logging
clipboard contents. A background clipboard reader can close its temporary
window after reading; ttser removes those abandoned transfers so they cannot
block a completed paste.

`Clipboard unreadable` means the clipboard owner advertised text, HTML, an image
or files but delivered invalid data, for example the empty PNG that
`maim -s | xclip -t image/png` leaves behind when the selection is cancelled.
No application can paste such content, so ttser inserts the dictation anyway and
leaves that selection empty afterwards. Valid content in a format ttser cannot
restore still prevents insertion, leaving the clipboard unchanged.

Use `systemctl --user stop ttser.service` to stop dictation. To disable startup
at future logins too, remove the dictation `exec` line from the i3 configuration.

## ri3 (Wayland)

The same service and `exec` line work on [ri3](https://github.com/kaaboaye/ri3),
which reads the i3 configuration. ri3 gives its services `WAYLAND_DISPLAY` and
`I3SOCK`, and ttser uses Wayland whenever `WAYLAND_DISPLAY` is set. Xwayland's
`DISPLAY` is ignored then: it reaches only X11 applications.

ttser needs these parts of ri3: i3's IPC, `zwp_input_method_manager_v2`,
`zwp_virtual_keyboard_manager_v1`, `ext_data_control_manager_v1`, and the
GlobalShortcuts interface of its desktop portal. A missing one stops the daemon at
startup and names it in the journal, before the model is loaded; the service
retries every five seconds. Install ri3's portal files as its
`docs/running.md` describes; for GlobalShortcuts they have to list that
interface.

### Push-to-talk key

The first start asks for Scroll Lock through the portal, and ri3 shows the
question: Enter allows it, Space picks another key. ri3 remembers the answer.
Alternatively a line in the ri3 configuration assigns a key without asking:

```i3
bindsym Scroll_Lock global io.github.kaaboaye.ttser push-to-talk
```

`ri3-msg -t shortcuts` lists and changes the assignment. Remove the old
`bindsym` lines for `ttser start`/`stop` and `--hotkey-keycode`, which is for
X11 only. The journal shows `Hotkey ready: Scroll Lock; assigned by the desktop`.
Refusing the question leaves the daemon running without a key until it is
allowed and the service restarted. If the portal restarts, ttser treats a held
key as released and asks again; ri3 answers without a question.

### Inserting text

The review window floats because of its fixed size, and ttser returns the
focus to the window that had it before through i3's IPC. If that window was
closed, insertion fails. To choose a method, ttser connects as an input method
for up to half a second and learns whether the focused field is a terminal:

| destination | method | clipboard |
| --- | --- | --- |
| text field, single line up to 4000 bytes without control characters | committed by the input method, like typed text | unchanged |
| terminal (`foot`, VTE, …) | Ctrl+Shift+V, so the terminal brackets the paste and runs no line | borrowed |
| other text field with line breaks, longer text, X11 applications and windows that do not report a field | Shift+Insert | borrowed |

The journal shows the choice as `Inserting dictation: field=..., method=...`.
A borrowed clipboard holds the dictation until the destination has read it,
then gets every format it had back. A clipboard manager reading the new
selection right away does not count as the destination. While fcitx5 or
another input method runs, the field is unknown and Shift+Insert is used. X11
applications whose Shift+Insert pastes the primary selection, like xterm, do
not get the text when ri3's `primary_selection` is disabled.

## Transcript review

The transcript review dialog floats automatically in i3 via its dialog and
transient-window hints, and in ri3 because of its fixed size; no extra binding
or floating rule is needed. On ri3 its `app_id` is `io.github.kaaboaye.ttser`. It requires
GTK 4. Enter pastes, Shift+Enter adds a newline, and Escape
cancels. See [review and feedback settings](usage.md#review-and-correction-feedback).
