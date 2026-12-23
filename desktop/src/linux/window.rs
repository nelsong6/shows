//! The Linux window: libmpv draws into a GL area, and the React overlay is a transparent
//! WebKit view over it, in one GTK window. It has the same interface as the Windows
//! compositor (`compositor.rs`), which `main.rs` drives either way.
//!
//! GTK runs on the main thread; other threads reach it by posting to its main loop.

use std::cell::RefCell;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use glow::HasContext;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use webkit2gtk::WebViewExt;

use crate::mpv::{
    Handle, MPV_RENDER_PARAM_API_TYPE, MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
    MPV_RENDER_PARAM_INVALID, MpvRenderParam,
};
use crate::webserver::WindowAction;

const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: i32 = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: i32 = 3;
const MPV_RENDER_PARAM_FLIP_Y: i32 = 4;
const MPV_RENDER_UPDATE_FRAME: u64 = 1;

/// The overlay's own title bar and window buttons, as its CSS draws them.
const TITLEBAR_H: i32 = 32;
const WINDOW_BUTTONS_W: i32 = 138;

type StatusUpdateCb = Box<dyn Fn(serde_json::Value) + Send + Sync>;
type PreviewResult = Result<shows_control::preview::VideoPreview, String>;

#[repr(C)]
struct MpvOpenglInitParams {
    get_proc_address: extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenglFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetProcAddress(name: *const c_char) -> *mut c_void;
}

unsafe extern "C" {
    fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
}
const LC_NUMERIC: c_int = 1;

extern "C" fn mpv_get_proc(_ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    unsafe { eglGetProcAddress(name) }
}

struct State {
    window: gtk::Window,
    area: gtk::GLArea,
    handle: Arc<Handle>,
    render: *mut c_void,
    gl: Option<glow::Context>,
    fullscreen: bool,
    on_top: bool,
    maximized: bool,
    pointer: Option<(i32, u32, i32, i32)>,
    preview: Option<mpsc::SyncSender<PreviewResult>>,
    status: Option<StatusUpdateCb>,
    quit: Option<Box<dyn Fn() + Send + Sync>>,
    /// The desktop's number for our "don't sleep or dim" request, while a video plays.
    awake: Option<u32>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

/// Runs `f` on the window's thread, ahead of drawing: a video keeps drawing, and what waits
/// for an idle moment then never runs.
fn post(f: impl FnOnce() + Send + 'static) {
    glib::MainContext::default().invoke_with_priority(glib::Priority::DEFAULT, f);
}

fn publish(update: serde_json::Value) {
    with(|s| {
        if let Some(cb) = &s.status {
            cb(update);
        }
    });
}

#[derive(Clone, Copy)]
pub struct Compositor {
    maximized: bool,
}

impl Compositor {
    pub fn create(
        handle: Arc<Handle>,
        overlay_url: &str,
    ) -> Result<Compositor, Box<dyn std::error::Error>> {
        glib::set_prgname(Some("shows"));
        gtk::init()?;
        // GTK takes the user's locale; mpv reads its numbers with a decimal point.
        unsafe { setlocale(LC_NUMERIC, c"C".as_ptr()) };

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("shows");
        window.set_icon_name(Some("shows"));
        window.set_decorated(false);
        // The overlay has the title bar; giving GTK an empty one of its own is what keeps
        // the desktop from drawing another above it.
        window.set_titlebar(Some(&gtk::Box::new(gtk::Orientation::Horizontal, 0)));
        window.set_default_size(1280, 752);
        window.maximize();

        let area = gtk::GLArea::new();
        area.set_auto_render(false);
        area.set_has_alpha(false);
        area.set_margin_top(TITLEBAR_H);
        let web = webkit2gtk::WebView::new();
        web.set_background_color(&gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
        web.connect_context_menu(|_, _, _, _| true);

        let layers = gtk::Overlay::new();
        layers.add(&area);
        layers.add_overlay(&web);
        window.add(&layers);
        let css = gtk::CssProvider::new();
        css.load_from_data(
            b"window { background-color: #000; } decoration { box-shadow: none; margin: 0; }",
        )?;
        gtk::StyleContext::add_provider_for_screen(
            &gdk::Screen::default().ok_or("there is no screen to open on")?,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                window: window.clone(),
                area: area.clone(),
                handle: handle.clone(),
                render: null_mut(),
                gl: None,
                fullscreen: false,
                on_top: false,
                maximized: true,
                pointer: None,
                preview: None,
                status: None,
                quit: None,
                awake: None,
            });
        });

        // The render context must exist before the runner loads a file.
        let (ready, realized) = mpsc::channel::<Result<(), String>>();
        area.connect_realize(move |area| {
            let _ = ready.send(create_render_context(area));
        });
        area.connect_render(|area, _| {
            render(area);
            glib::Propagation::Stop
        });
        area.add_tick_callback(|area, _| {
            let fresh = with(|s| {
                !s.render.is_null()
                    && unsafe { (s.handle.api.render_context_update)(s.render) }
                        & MPV_RENDER_UPDATE_FRAME
                        != 0
            });
            if fresh == Some(true) {
                area.queue_render();
            }
            glib::ControlFlow::Continue
        });

        // The overlay draws the title bar; its empty part drags the window.
        web.connect_button_press_event(|web, event| {
            let (x, y) = event.position();
            let (rx, ry) = event.root();
            let at = (event.button() as i32, event.time(), rx as i32, ry as i32);
            let drag = with(|s| {
                s.pointer = Some(at);
                !s.fullscreen
                    && !s.on_top
                    && at.0 == 1
                    && (y as i32) < TITLEBAR_H
                    && (x as i32) < web.allocated_width() - WINDOW_BUTTONS_W
            });
            if drag != Some(true) {
                return glib::Propagation::Proceed;
            }
            if event.event_type() == gdk::EventType::DoubleButtonPress {
                act(WindowAction::Maximize);
            } else {
                act(WindowAction::BeginDrag);
            }
            glib::Propagation::Stop
        });
        window.connect_window_state_event(|_, event| {
            let state = event.new_window_state();
            let maximized = state.contains(gdk::WindowState::MAXIMIZED);
            let fullscreen = state.contains(gdk::WindowState::FULLSCREEN);
            let on_top = with(|s| {
                s.maximized = maximized;
                s.fullscreen = fullscreen;
                s.on_top
            });
            layout();
            publish(serde_json::json!({
                "window_maximized": maximized,
                "window_fullscreen": fullscreen,
                "window_on_top": on_top.unwrap_or(false),
            }));
            glib::Propagation::Proceed
        });
        window.connect_delete_event(|_, _| {
            close();
            glib::Propagation::Stop
        });

        web.load_uri(overlay_url);
        window.show_all();
        web.grab_focus();
        glib::timeout_add_local(Duration::from_secs(5), || {
            stay_awake_while_playing();
            glib::ControlFlow::Continue
        });
        loop {
            match realized.try_recv() {
                Ok(result) => {
                    result?;
                    break;
                }
                Err(_) => {
                    gtk::main_iteration();
                }
            }
        }
        Ok(Compositor { maximized: true })
    }

    /// Opens maximized every time, so there is never a first size to fit.
    pub fn has_saved(&self) -> bool {
        true
    }

    pub fn maximized(&self) -> bool {
        self.maximized
    }

    pub fn auto_fit(&self, _vw: i32, _vh: i32) {}

    pub fn set_status_callback(&self, cb: StatusUpdateCb) {
        with(|s| s.status = Some(cb));
    }

    pub fn window_action_callback(&self) -> Box<dyn Fn(WindowAction) + Send + Sync> {
        Box::new(|action| {
            post(move || act(action));
        })
    }

    pub fn fullscreen_callback(&self) -> Box<dyn Fn() -> Result<(), String> + Send + Sync> {
        Box::new(|| {
            post(|| {
                let Some((window, fullscreen)) = with(|s| (s.window.clone(), s.fullscreen)) else {
                    return;
                };
                if fullscreen {
                    window.unfullscreen();
                } else {
                    window.fullscreen();
                }
            });
            Ok(())
        })
    }

    pub fn stay_on_top_callback(&self) -> Box<dyn Fn(bool) + Send + Sync> {
        Box::new(|on_top| {
            post(move || {
                if let Some(window) = with(|s| {
                    s.on_top = on_top;
                    s.window.clone()
                }) {
                    window.set_keep_above(on_top);
                }
                layout();
                publish(serde_json::json!({ "window_on_top": on_top }));
            });
        })
    }

    pub fn preview_callback(&self) -> crate::webserver::PreviewCb {
        Box::new(|| {
            let (reply, result) = mpsc::sync_channel(1);
            post(move || {
                if let Some(area) = with(|s| {
                    s.preview = Some(reply);
                    s.area.clone()
                }) {
                    area.queue_render();
                }
            });
            result
                .recv_timeout(Duration::from_millis(500))
                .map_err(|_| "The target window did not provide a video preview within 500 ms")?
        })
    }

    pub fn set_quit(&self, cb: Box<dyn Fn() + Send + Sync>) {
        with(|s| s.quit = Some(cb));
    }

    pub fn run(&self) {
        gtk::main();
        // Freed while its GL context still exists.
        if let Some(state) = STATE.with(|s| s.borrow_mut().take()) {
            state.area.make_current();
            unsafe { (state.handle.api.render_context_free)(state.render) };
        }
    }
}

/// The video sits below the overlay's title bar, or fills the window when there is none.
fn layout() {
    if let Some((area, bare)) = with(|s| (s.area.clone(), s.fullscreen || s.on_top)) {
        area.set_margin_top(if bare { 0 } else { TITLEBAR_H });
    }
}

fn act(action: WindowAction) {
    let Some((window, maximized, pointer)) = with(|s| (s.window.clone(), s.maximized, s.pointer))
    else {
        return;
    };
    match action {
        WindowAction::Minimize => window.iconify(),
        WindowAction::Maximize if maximized => window.unmaximize(),
        WindowAction::Maximize => window.maximize(),
        WindowAction::Close => close(),
        WindowAction::BeginDrag => {
            if let Some((button, time, x, y)) = pointer {
                window.begin_move_drag(button, x, y, time);
            }
        }
    }
}

fn close() {
    if let Some(Some(quit)) = with(|s| s.quit.take()) {
        quit();
    }
    gtk::main_quit();
}

fn create_render_context(area: &gtk::GLArea) -> Result<(), String> {
    area.make_current();
    if let Some(e) = area.error() {
        return Err(format!("the video area has no OpenGL: {e}"));
    }
    let gl = unsafe {
        glow::Context::from_loader_function(|name| {
            CString::new(name).map_or(null_mut(), |n| eglGetProcAddress(n.as_ptr())) as *const _
        })
    };
    let mut init = MpvOpenglInitParams {
        get_proc_address: mpv_get_proc,
        get_proc_address_ctx: null_mut(),
    };
    let mut params = [
        MpvRenderParam {
            kind: MPV_RENDER_PARAM_API_TYPE,
            data: c"opengl".as_ptr() as *mut c_void,
        },
        MpvRenderParam {
            kind: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
            data: (&raw mut init).cast(),
        },
        MpvRenderParam {
            kind: MPV_RENDER_PARAM_INVALID,
            data: null_mut(),
        },
    ];
    with(|s| {
        let made = unsafe {
            (s.handle.api.render_context_create)(&mut s.render, s.handle.ctx, params.as_mut_ptr())
        };
        if made < 0 {
            return Err(format!("mpv_render_context_create failed: {made}"));
        }
        log::info!("drawing video with {}", unsafe {
            gl.get_parameter_string(glow::RENDERER)
        });
        s.gl = Some(gl);
        Ok(())
    })
    .ok_or("the window closed while opening")?
}

fn render(area: &gtk::GLArea) {
    with(|s| {
        let Some(gl) = &s.gl else { return };
        let scale = area.scale_factor();
        let (w, h) = (
            area.allocated_width() * scale,
            area.allocated_height() * scale,
        );
        let bound = unsafe { gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
        let mut fbo = MpvOpenglFbo {
            fbo: bound,
            w,
            h,
            internal_format: 0,
        };
        let mut flip: c_int = 1;
        let mut block: c_int = 0;
        let mut params = [
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&raw mut fbo).cast(),
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_FLIP_Y,
                data: (&raw mut flip).cast(),
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&raw mut block).cast(),
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_INVALID,
                data: null_mut(),
            },
        ];
        unsafe { (s.handle.api.render_context_render)(s.render, params.as_mut_ptr()) };
        if let Some(reply) = s.preview.take() {
            let _ = reply.try_send(preview(gl, &s.handle, bound, w, h));
        }
    });
}

/// The frame just drawn, scaled to the remote's preview size.
fn preview(gl: &glow::Context, handle: &Handle, drawn: i32, w: i32, h: i32) -> PreviewResult {
    use shows_control::preview::{HEIGHT, VideoPreview, WIDTH};
    let started = std::time::Instant::now();
    if handle.get_property("path").is_none() {
        return Err("No video is loaded on the target".into());
    }
    let (pw, ph) = (WIDTH as i32, HEIGHT as i32);
    let mut pixels = vec![0u8; WIDTH * HEIGHT * 4];
    unsafe {
        let source = std::num::NonZeroU32::new(drawn as u32).map(glow::NativeFramebuffer);
        let target = gl.create_framebuffer()?;
        let buffer = gl.create_renderbuffer()?;
        gl.bind_renderbuffer(glow::RENDERBUFFER, Some(buffer));
        gl.renderbuffer_storage(glow::RENDERBUFFER, glow::RGBA8, pw, ph);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, source);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target));
        gl.framebuffer_renderbuffer(
            glow::DRAW_FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::RENDERBUFFER,
            Some(buffer),
        );
        // OpenGL's rows run bottom up; the preview's run top down.
        gl.blit_framebuffer(
            0,
            0,
            w,
            h,
            0,
            ph,
            pw,
            0,
            glow::COLOR_BUFFER_BIT,
            glow::LINEAR,
        );
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(target));
        gl.read_pixels(
            0,
            0,
            pw,
            ph,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut pixels)),
        );
        let error = gl.get_error();
        gl.bind_framebuffer(glow::FRAMEBUFFER, source);
        gl.bind_renderbuffer(glow::RENDERBUFFER, None);
        gl.delete_framebuffer(target);
        gl.delete_renderbuffer(buffer);
        if error != glow::NO_ERROR {
            return Err(format!("Video preview capture failed (GL {error:#x})"));
        }
    }
    VideoPreview::from_rgba(
        &pixels,
        w as f64 / h as f64,
        started.elapsed().as_secs_f64() * 1000.0,
    )
}

/// The desktop sleeps on its idle timer with nobody at the keyboard, so ask it not to
/// while a video plays, and take that back when it stops.
fn stay_awake_while_playing() {
    let Some((playing, awake)) = with(|s| {
        let is = |name: &str| s.handle.get_property(name).as_deref() == Some("yes");
        (!is("pause") && !is("core-idle"), s.awake)
    }) else {
        return;
    };
    let asked = match (playing, awake) {
        (true, None) => screen_saver("Inhibit", &("shows", "playing a video").to_variant())
            .and_then(|reply| reply.child_value(0).get::<u32>()),
        (false, Some(cookie)) => {
            screen_saver("UnInhibit", &(cookie,).to_variant());
            None
        }
        _ => return,
    };
    with(|s| s.awake = asked);
}

fn screen_saver(method: &str, args: &glib::Variant) -> Option<glib::Variant> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .inspect_err(|e| log::warn!("no session bus to keep the PC awake with: {e}"))
        .ok()?;
    bus.call_sync(
        Some("org.freedesktop.ScreenSaver"),
        "/ScreenSaver",
        "org.freedesktop.ScreenSaver",
        method,
        Some(args),
        None,
        gio::DBusCallFlags::NONE,
        2000,
        gio::Cancellable::NONE,
    )
    .inspect_err(|e| log::warn!("the desktop refused {method}: {e}"))
    .ok()
}
