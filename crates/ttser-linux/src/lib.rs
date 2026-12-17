pub mod daemon;
pub mod desktop;
pub mod hotkey;
pub mod ipc;
mod review;
mod wayland;
mod x11;

/// How Wayland compositors and the desktop portal know this application. The portal
/// requires a desktop file of this name.
const APP_ID: &str = "io.github.kaaboaye.ttser";
