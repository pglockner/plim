use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use image::imageops::FilterType;
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

use crate::cover::CoverArt;
use crate::ui::{Command, VOLUME_STEP};

const DEFAULT_WINDOW_PX: u32 = 360;

#[derive(Debug)]
pub enum CoverWindowEvent {
    SetCover {
        title: String,
        cover: Option<CoverArt>,
    },
    SetTitle(String),
    Close,
}

#[derive(Clone)]
pub struct CoverWindowHandle {
    proxy: EventLoopProxy<CoverWindowEvent>,
}

impl CoverWindowHandle {
    pub fn set_cover(&self, title: String, cover: Option<CoverArt>) {
        let _ = self
            .proxy
            .send_event(CoverWindowEvent::SetCover { title, cover });
    }

    pub fn set_title(&self, title: String) {
        let _ = self.proxy.send_event(CoverWindowEvent::SetTitle(title));
    }

    pub fn close(&self) {
        let _ = self.proxy.send_event(CoverWindowEvent::Close);
    }
}

/// Create the winit event loop on the main thread and return both the event loop and a thread-safe handle.
pub fn create_event_loop() -> Result<(EventLoop<CoverWindowEvent>, CoverWindowHandle), String> {
    let mut builder = EventLoop::<CoverWindowEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        // Started from a terminal, plim must not take the keyboard from it.
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_activate_ignoring_other_apps(false);
    }
    let event_loop = builder
        .build()
        .map_err(|e| format!("failed to initialize cover window event loop: {e}"))?;
    let handle = CoverWindowHandle {
        proxy: event_loop.create_proxy(),
    };
    Ok((event_loop, handle))
}

/// Run the borderless square cover-art window event loop on the main thread.
pub fn run_event_loop(
    event_loop: EventLoop<CoverWindowEvent>,
    cmd_tx: Sender<Command>,
) -> Result<(), String> {
    let mut app = CoverWindowApp {
        cmd_tx,
        can_hide: free_unix::can_hide(&event_loop),
        window: None,
        hidden: false,
        context: None,
        surface: None,
        current_cover: None,
        current_title: "plim".to_string(),
        modifiers: ModifiersState::empty(),
    };

    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("cover window event loop error: {e}"))
}

/// What differs on Linux and the BSDs, the systems where winit has Wayland and X11 backends.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "redox",
        target_os = "emscripten"
    ))
))]
mod free_unix {
    use winit::event_loop::EventLoop;
    use winit::platform::wayland::{EventLoopExtWayland, WindowAttributesExtWayland};
    use winit::window::WindowAttributes;

    use super::CoverWindowEvent;

    /// Wayland has no way to hide a window (winit's `set_visible` does nothing there), so the
    /// window is closed instead. The same Linux binary also runs on X11, so this is checked at
    /// run time.
    pub fn can_hide(event_loop: &EventLoop<CoverWindowEvent>) -> bool {
        !event_loop.is_wayland()
    }

    /// Name the window `plim` (the Wayland app ID and the X11 `WM_CLASS`), so window manager
    /// rules can match it; its title changes with every track. winit keeps one name for both,
    /// so this one call sets the two.
    pub fn with_app_name(attrs: WindowAttributes) -> WindowAttributes {
        attrs.with_name("plim", "plim")
    }
}

#[cfg(not(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "redox",
        target_os = "emscripten"
    ))
)))]
mod free_unix {
    use winit::event_loop::EventLoop;
    use winit::window::WindowAttributes;

    use super::CoverWindowEvent;

    pub fn can_hide(_event_loop: &EventLoop<CoverWindowEvent>) -> bool {
        true
    }

    pub fn with_app_name(attrs: WindowAttributes) -> WindowAttributes {
        attrs
    }
}

/// Put the window in front of other apps' windows without making plim the active app, so the
/// keyboard stays with the terminal. Other windows can cover it again later.
#[cfg(target_os = "macos")]
fn bring_to_front(window: &Window) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return;
    };
    // SAFETY: this runs on the main thread (the event loop's), and `ns_view` is the window's
    // NSView, alive as long as `window`. `-[NSView window]` returns the NSWindow or nil.
    unsafe {
        let view: &AnyObject = appkit.ns_view.cast().as_ref();
        let ns_window: *mut AnyObject = msg_send![view, window];
        if let Some(ns_window) = ns_window.as_ref() {
            let _: () = msg_send![ns_window, orderFrontRegardless];
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn bring_to_front(_window: &Window) {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Closed,
    Hidden,
    Visible,
}

/// What a new track does to the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Create the window and bring it to the front.
    Open,
    /// Show the hidden window again and bring it to the front.
    Show,
    /// Draw the new art where the window is, without raising it.
    Redraw,
    Hide,
    Close,
    Nothing,
}

fn next_step(shown: Shown, has_art: bool, can_hide: bool) -> Step {
    match (shown, has_art) {
        (Shown::Closed, true) => Step::Open,
        (Shown::Hidden, true) => Step::Show,
        (Shown::Visible, true) => Step::Redraw,
        (Shown::Visible, false) if can_hide => Step::Hide,
        (Shown::Visible, false) => Step::Close,
        (Shown::Closed | Shown::Hidden, false) => Step::Nothing,
    }
}

struct CoverWindowApp {
    cmd_tx: Sender<Command>,
    can_hide: bool,
    window: Option<Arc<Window>>,
    hidden: bool,
    context: Option<Context<Arc<Window>>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    current_cover: Option<CoverArt>,
    current_title: String,
    modifiers: ModifiersState,
}

impl CoverWindowApp {
    fn shown(&self) -> Shown {
        match self.window {
            None => Shown::Closed,
            Some(_) if self.hidden => Shown::Hidden,
            Some(_) => Shown::Visible,
        }
    }

    fn close_window(&mut self) {
        // The surface and context hold the window, so they go first.
        self.surface = None;
        self.context = None;
        self.window = None;
        self.hidden = false;
    }

    fn ensure_window(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(&self.current_title)
            .with_inner_size(LogicalSize::new(DEFAULT_WINDOW_PX, DEFAULT_WINDOW_PX))
            .with_decorations(false)
            .with_resizable(false);
        let attrs = free_unix::with_app_name(attrs);

        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                if let Ok(ctx) = Context::new(Arc::clone(&win))
                    && let Ok(surf) = Surface::new(&ctx, Arc::clone(&win))
                {
                    self.context = Some(ctx);
                    self.surface = Some(surf);
                    self.window = Some(win);
                }
            }
            Err(_) => {
                // Display unavailable; keep audio playing cleanly.
            }
        }
    }

    fn redraw(&mut self) {
        let (Some(window), Some(surface)) = (self.window.as_ref(), self.surface.as_mut()) else {
            return;
        };

        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return;
        };

        if surface.resize(w, h).is_err() {
            return;
        }

        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };

        let width = w.get();
        let height = h.get();

        if let Some(cover) = &self.current_cover {
            let resized = cover
                .image
                .resize_to_fill(width, height, FilterType::Triangle)
                .to_rgb8();
            for (dst, px) in buffer.iter_mut().zip(resized.pixels()) {
                let [r, g, b] = px.0;
                *dst = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            }
        } else {
            // Only a hidden window has no art: paint it dark so it never keeps an old cover.
            buffer.fill(0x0018_181B);
        }

        let _ = buffer.present();
    }
}

impl ApplicationHandler<CoverWindowEvent> for CoverWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.current_cover.is_some() {
            self.ensure_window(event_loop);
            self.redraw();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: CoverWindowEvent) {
        match event {
            CoverWindowEvent::SetCover { title, cover } => {
                self.current_title = title;
                self.current_cover = cover;
                match next_step(self.shown(), self.current_cover.is_some(), self.can_hide) {
                    Step::Open => {
                        self.ensure_window(event_loop);
                        self.redraw();
                        if let Some(win) = &self.window {
                            bring_to_front(win);
                        }
                    }
                    Step::Show => {
                        // Draw the new art before showing, so the old one never flashes (macOS
                        // keeps what is drawn while hidden; X11 drops it, and the request below
                        // paints the window once it is mapped).
                        self.redraw();
                        if let Some(win) = &self.window {
                            win.set_title(&self.current_title);
                            win.set_visible(true);
                            win.request_redraw();
                            bring_to_front(win);
                        }
                        self.hidden = false;
                    }
                    Step::Redraw => {
                        if let Some(win) = &self.window {
                            win.set_title(&self.current_title);
                            win.request_redraw();
                        }
                        self.redraw();
                    }
                    Step::Hide => {
                        // Hiding keeps the window where the user dragged it.
                        if let Some(win) = &self.window {
                            win.set_visible(false);
                        }
                        self.hidden = true;
                    }
                    Step::Close => self.close_window(),
                    Step::Nothing => {}
                }
            }
            CoverWindowEvent::SetTitle(title) => {
                self.current_title = title;
                if let Some(win) = &self.window {
                    win.set_title(&self.current_title);
                }
            }
            CoverWindowEvent::Close => {
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        // Events from a window that was just closed (Wayland) or hidden are still handled: a key
        // pressed or a close asked for just before is the user's input to plim, not stale.
        match event {
            WindowEvent::CloseRequested => {
                let _ = self.cmd_tx.send(Command::Quit);
                event_loop.exit();
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                // Allow dragging the borderless window smoothly from anywhere inside it.
                if let Some(win) = &self.window {
                    let _ = win.drag_window();
                }
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if key_event.state == ElementState::Pressed
                    && let Some(cmd) = map_winit_key(&key_event, self.modifiers)
                {
                    let is_quit = cmd == Command::Quit;
                    let _ = self.cmd_tx.send(cmd);
                    if is_quit {
                        event_loop.exit();
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
            }
            _ => {}
        }
    }
}

fn map_winit_key(event: &KeyEvent, modifiers: ModifiersState) -> Option<Command> {
    if modifiers.control_key()
        && let Key::Character(c) = &event.logical_key
        && c.eq_ignore_ascii_case("c")
    {
        return Some(Command::Quit);
    }

    match &event.logical_key {
        Key::Named(NamedKey::Space) => Some(Command::TogglePause),
        Key::Named(NamedKey::ArrowLeft) => Some(Command::Seek(-5.0)),
        Key::Named(NamedKey::ArrowRight) => Some(Command::Seek(5.0)),
        Key::Named(NamedKey::ArrowDown) => Some(Command::Seek(-60.0)),
        Key::Named(NamedKey::ArrowUp) => Some(Command::Seek(60.0)),
        Key::Named(NamedKey::Enter) => Some(Command::NextTrack),
        Key::Named(NamedKey::Escape) => Some(Command::Escape),
        Key::Character(s) => match s.as_str() {
            " " | "p" | "P" => Some(Command::TogglePause),
            "9" | "-" | "_" => Some(Command::VolumeDelta(-VOLUME_STEP)),
            "0" | "+" | "=" => Some(Command::VolumeDelta(VOLUME_STEP)),
            "m" | "M" => Some(Command::ToggleMute),
            "<" | "," => Some(Command::PrevTrack),
            ">" | "." => Some(Command::NextTrack),
            "v" | "V" => Some(Command::CycleView),
            "?" => Some(Command::ToggleHelp),
            "q" | "Q" => Some(Command::Quit),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_without_art_closes_the_window_where_it_cannot_be_hidden() {
        // On Wayland, hiding does nothing and the old art would stay up.
        assert_eq!(next_step(Shown::Visible, false, false), Step::Close);
        assert_eq!(next_step(Shown::Visible, false, true), Step::Hide);
        // The next track with art opens a new window.
        assert_eq!(next_step(Shown::Closed, true, false), Step::Open);
    }

    #[test]
    fn track_without_art_never_opens_or_shows_the_window() {
        // A first track without art, and a second one in a row.
        assert_eq!(next_step(Shown::Closed, false, true), Step::Nothing);
        assert_eq!(next_step(Shown::Closed, false, false), Step::Nothing);
        assert_eq!(next_step(Shown::Hidden, false, true), Step::Nothing);
    }

    #[test]
    fn window_is_raised_only_when_it_appears() {
        assert_eq!(next_step(Shown::Closed, true, true), Step::Open);
        assert_eq!(next_step(Shown::Hidden, true, true), Step::Show);
        assert_eq!(next_step(Shown::Visible, true, true), Step::Redraw);
    }
}
