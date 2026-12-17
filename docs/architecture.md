# Architecture

| Package | Responsibility |
| --- | --- |
| `ttser-core` | YAML settings, audio capture/feedback, resampling, Whisper, optional local history, correction feedback, state machine and dictation controller |
| `ttser-linux` | GTK transcript review, X11 and ri3 (Wayland) text insertion and push-to-talk, Unix socket transport, process signals and single-instance lock |
| `ttser` | CLI parsing and wiring |

`ttser-core::TextOutput` and `TranscriptReview` separate insertion from approval:

```rust
fn insert(&mut self, text: &str) -> anyhow::Result<()>;
fn review(&mut self, text: &str, cancelled: &AtomicBool) -> anyhow::Result<Option<String>>;
```

Review returns approved text or cancellation. Core saves changed approvals in the history record’s `corrected_text` field
before insertion, preserving the original in `transcript.text`. The Linux adapter implements
the GTK 4 editor in Rust, in the same process as the daemon. A dedicated GTK
thread receives review requests from the dictation worker and continues serving
the clipboard between reviews. Text stays in memory; the event loop observes
cancellation and destroys the window before acknowledging shutdown. i3 recognizes
the window as a transient dialog. All product code
is Rust; Python is confined to integration tests.

An implementation owns focus, clipboard lifetime and keyboard injection details.
Core never sees X11 windows, selection atoms, Unix sockets or platform keycodes.
Frontends use `Controller::request(Command)` for Start, Stop, Status and Shutdown;
the Linux adapter carries those commands over a Unix socket. Audio uses CPAL's
existing platform abstraction.

`desktop::Session` picks the backend once per process: Wayland when
`WAYLAND_DISPLAY` or `XDG_SESSION_TYPE=wayland` says so, because Xwayland's
`DISPLAY` reaches only X11 applications. Both backends share the GTK editor.

On X11, `serve` uses a dedicated X11 connection to own the push-to-talk
key (keycode 78; configurable with `--hotkey-keycode`, disabled with `--no-hotkey`).
XKB detectable auto-repeat distinguishes physical releases from repeats;
one consumer filters repeated presses and submits Start/Stop in event order.
This avoids reordering commands from independently spawned shortcut clients.

On Wayland (`wayland` module) the compositor owns keys, focus and the clipboard,
so ttser asks it through standard protocols. The key comes from the
GlobalShortcuts portal, which reports press and release in order; the daemon
re-binds after a portal restart and treats it as a release. Before review, i3's
IPC names the focused window, and after approval focuses it again, failing if it
was closed. To insert, ttser briefly connects as an input method
(`input-method-v2`) to learn what the focused field is. Single-line text for an
ordinary field is committed directly, without the clipboard. Terminals and
multi-line or long text are pasted through `ext-data-control-v1` and a virtual
keyboard: Ctrl+Shift+V in terminals, Shift+Insert elsewhere. Every clipboard
format is read before the paste and offered again afterwards by a thread that
serves it until the next copy. ri3 is the supported compositor: other Wayland
desktops lack either i3's IPC or the portal.

A future macOS/Windows integration can implement `TextOutput` and `TranscriptReview` in its own crate
and connect its CLI, hotkey handler or UI to the same controller. The current
desktop adapter supports X11 and ri3; other Wayland compositors, macOS and Windows integration,
cloud transcription and model download/management are outside this MVP.
