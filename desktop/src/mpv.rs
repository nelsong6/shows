//! Minimal libmpv FFI, loaded dynamically from `libmpv-2.dll` (no build-time
//! linking). Exposes just what the player and the compositor need: a core
//! handle (commands / properties / events) and the render API (software now,
//! OpenGL-via-ANGLE next) used to composite video into the DirectComposition
//! visual under the transparent WebView2 overlay.
//!
//! This is the only place that touches libmpv's C ABI; everything above it is
//! safe Rust.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::Arc;

use shows_core::direct::DirectFile;

// ── render-API parameter ABI (mpv/render.h) ─────────────────────────────
pub const MPV_RENDER_PARAM_INVALID: i32 = 0;
pub const MPV_RENDER_PARAM_API_TYPE: i32 = 1;
pub const MPV_RENDER_PARAM_SW_SIZE: i32 = 17;
pub const MPV_RENDER_PARAM_SW_FORMAT: i32 = 18;
pub const MPV_RENDER_PARAM_SW_STRIDE: i32 = 19;
pub const MPV_RENDER_PARAM_SW_POINTER: i32 = 20;
pub const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: i32 = 12;

#[repr(C)]
pub struct MpvRenderParam {
    pub kind: i32,
    pub data: *mut c_void,
}

// ── event ABI (mpv/client.h) ─────────────────────────────────────────────
pub const MPV_EVENT_NONE: c_int = 0;
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
pub const MPV_EVENT_FILE_LOADED: c_int = 8;
pub const MPV_EVENT_END_FILE: c_int = 7;
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
pub const MPV_EVENT_HOOK: c_int = 25;
pub const MPV_EVENT_LOG_MESSAGE: c_int = 2;
pub const MPV_END_FILE_REASON_EOF: c_int = 0;
pub const MPV_END_FILE_REASON_ERROR: c_int = 4;

#[repr(C)]
pub struct MpvEvent {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct MpvEventEndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
    pub playlist_insert_id: i64,
    pub playlist_insert_num_entries: c_int,
}

#[repr(C)]
struct MpvEventLogMessage {
    prefix: *const c_char,
    level: *const c_char,
    text: *const c_char,
    log_level: c_int,
}

/// What a log-message event says, with the part of mpv saying it.
///
/// # Safety
/// `ev` is the event [`Handle::wait_event`] returned last.
pub unsafe fn log_text(ev: *const MpvEvent) -> Option<String> {
    unsafe {
        let said = (*ev).data as *const MpvEventLogMessage;
        if said.is_null() || (*said).text.is_null() || (*said).prefix.is_null() {
            return None;
        }
        let prefix = CStr::from_ptr((*said).prefix).to_string_lossy();
        let text = CStr::from_ptr((*said).text).to_string_lossy();
        Some(format!("{prefix}: {}", text.trim_end()))
    }
}

#[repr(C)]
pub struct MpvEventHook {
    pub name: *const c_char,
    pub id: u64,
}

// ── custom streams (mpv/stream_cb.h) ─────────────────────────────────────
pub const MPV_ERROR_LOADING_FAILED: c_int = -13;

#[repr(C)]
pub struct MpvStreamCbInfo {
    pub cookie: *mut c_void,
    pub read_fn: Option<unsafe extern "C" fn(*mut c_void, *mut c_char, u64) -> i64>,
    pub seek_fn: Option<unsafe extern "C" fn(*mut c_void, i64) -> i64>,
    pub size_fn: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    pub close_fn: Option<unsafe extern "C" fn(*mut c_void)>,
    pub cancel_fn: Option<unsafe extern "C" fn(*mut c_void)>,
}
type FnStreamOpen = unsafe extern "C" fn(*mut c_void, *mut c_char, *mut MpvStreamCbInfo) -> c_int;

/// Finds the file an address of a custom protocol names.
type OpenFile = Box<dyn Fn(&str) -> Option<DirectFile> + Send + Sync>;

unsafe extern "C" fn stream_open(
    user: *mut c_void,
    uri: *mut c_char,
    info: *mut MpvStreamCbInfo,
) -> c_int {
    let (open, uri) = unsafe { (&*(user as *const OpenFile), CStr::from_ptr(uri)) };
    let Some(file) = uri.to_str().ok().and_then(open) else {
        return MPV_ERROR_LOADING_FAILED;
    };
    // mpv closes every stream it opened, which frees this.
    let cookie = Box::into_raw(Box::new(file)) as *mut c_void;
    unsafe {
        *info = MpvStreamCbInfo {
            cookie,
            read_fn: Some(stream_read),
            seek_fn: Some(stream_seek),
            size_fn: Some(stream_size),
            close_fn: Some(stream_close),
            cancel_fn: Some(stream_cancel),
        };
    }
    0
}
unsafe extern "C" fn stream_read(cookie: *mut c_void, buf: *mut c_char, len: u64) -> i64 {
    let (file, buf) = unsafe {
        // mpv's buffer isn't initialized memory; a slice has to be.
        std::ptr::write_bytes(buf, 0, len as usize);
        (
            &*(cookie as *const DirectFile),
            std::slice::from_raw_parts_mut(buf as *mut u8, len as usize),
        )
    };
    file.read(buf).map_or(-1, |n| n as i64)
}
unsafe extern "C" fn stream_seek(cookie: *mut c_void, to: i64) -> i64 {
    unsafe { &*(cookie as *const DirectFile) }.seek(to.max(0) as u64);
    to
}
unsafe extern "C" fn stream_size(cookie: *mut c_void) -> i64 {
    unsafe { &*(cookie as *const DirectFile) }.size() as i64
}
unsafe extern "C" fn stream_close(cookie: *mut c_void) {
    drop(unsafe { Box::from_raw(cookie as *mut DirectFile) });
}
unsafe extern "C" fn stream_cancel(cookie: *mut c_void) {
    unsafe { &*(cookie as *const DirectFile) }.cancel();
}

// ── dynamically-loaded entry points ──────────────────────────────────────
type FnCreate = unsafe extern "C" fn() -> *mut c_void;
type FnInit = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnTerminate = unsafe extern "C" fn(*mut c_void);
type FnSetOpt = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnSetPropStr = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnGetPropStr = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnCommand = unsafe extern "C" fn(*mut c_void, *const *const c_char) -> c_int;
type FnObserve = unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int) -> c_int;
type FnWaitEvent = unsafe extern "C" fn(*mut c_void, f64) -> *mut MpvEvent;
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnRequestLog = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
type FnWakeup = unsafe extern "C" fn(*mut c_void);
type FnFree = unsafe extern "C" fn(*mut c_void);
type FnHookAdd = unsafe extern "C" fn(*mut c_void, u64, *const c_char, c_int) -> c_int;
type FnHookContinue = unsafe extern "C" fn(*mut c_void, u64) -> c_int;
type FnStreamCbAddRo =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, FnStreamOpen) -> c_int;
type FnRenderCtxCreate =
    unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut MpvRenderParam) -> c_int;
type FnRenderCtxRender = unsafe extern "C" fn(*mut c_void, *mut MpvRenderParam) -> c_int;
type FnRenderCtxUpdate = unsafe extern "C" fn(*mut c_void) -> u64;
type FnRenderCtxFree = unsafe extern "C" fn(*mut c_void);

/// Resolved libmpv entry points (kept alive for the process via a leaked
/// `Library`, so the function pointers stay valid).
pub struct Api {
    pub create: FnCreate,
    pub initialize: FnInit,
    pub terminate_destroy: FnTerminate,
    pub set_option_string: FnSetOpt,
    pub set_property_string: FnSetPropStr,
    pub get_property_string: FnGetPropStr,
    pub command: FnCommand,
    pub observe_property: FnObserve,
    pub wait_event: FnWaitEvent,
    pub error_string: FnErrorString,
    pub request_log_messages: FnRequestLog,
    pub wakeup: FnWakeup,
    pub free: FnFree,
    pub hook_add: FnHookAdd,
    pub hook_continue: FnHookContinue,
    pub stream_cb_add_ro: FnStreamCbAddRo,
    pub render_context_create: FnRenderCtxCreate,
    pub render_context_render: FnRenderCtxRender,
    /// Returns mpv's update flags; `MPV_RENDER_UPDATE_FRAME` (bit 0) means a new
    /// video frame is ready. Used to gate the render pump so the same frame is not
    /// re-rendered ~60x/sec (which leaks committed memory, even while paused).
    pub render_context_update: FnRenderCtxUpdate,
    pub render_context_free: FnRenderCtxFree,
}

impl Api {
    /// Load `libmpv-2.dll` and resolve the entry points. The DLL is leaked
    /// (never unloaded) so the resolved function pointers remain valid.
    pub fn load() -> Result<Arc<Api>, String> {
        unsafe {
            let name = if cfg!(windows) {
                "libmpv-2.dll"
            } else {
                "libmpv.so.2"
            };
            let lib = libloading::Library::new(name).map_err(|e| e.to_string())?;
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes())
                        .map_err(|e| e.to_string())?
                };
            }
            let api = Api {
                create: sym!("mpv_create"),
                initialize: sym!("mpv_initialize"),
                terminate_destroy: sym!("mpv_terminate_destroy"),
                set_option_string: sym!("mpv_set_option_string"),
                set_property_string: sym!("mpv_set_property_string"),
                get_property_string: sym!("mpv_get_property_string"),
                command: sym!("mpv_command"),
                observe_property: sym!("mpv_observe_property"),
                wait_event: sym!("mpv_wait_event"),
                error_string: sym!("mpv_error_string"),
                request_log_messages: sym!("mpv_request_log_messages"),
                wakeup: sym!("mpv_wakeup"),
                free: sym!("mpv_free"),
                hook_add: sym!("mpv_hook_add"),
                hook_continue: sym!("mpv_hook_continue"),
                stream_cb_add_ro: sym!("mpv_stream_cb_add_ro"),
                render_context_create: sym!("mpv_render_context_create"),
                render_context_render: sym!("mpv_render_context_render"),
                render_context_update: sym!("mpv_render_context_update"),
                render_context_free: sym!("mpv_render_context_free"),
            };
            std::mem::forget(lib);
            Ok(Arc::new(api))
        }
    }
}

/// A libmpv core handle. `Send`/`Sync`: libmpv's client API is documented as
/// safe to call from multiple threads, which is how the runner (commands),
/// control server (properties), and event pump all share one handle.
pub struct Handle {
    pub api: Arc<Api>,
    pub ctx: *mut c_void,
}

unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// Create + initialize a core configured for embedded render-API output
    /// (no window of its own).
    pub fn create(api: Arc<Api>) -> Result<Handle, String> {
        let ctx = unsafe { (api.create)() };
        if ctx.is_null() {
            return Err("mpv_create returned null".into());
        }
        let h = Handle { api, ctx };
        // Sensible defaults for the round-robin player; ignore individual failures.
        // `vo=libmpv` is critical: it routes ALL video through the embedded
        // render context. Without it mpv defaults to `vo=gpu`, which spawns
        // its own top-level window in addition to our composited render — the
        // user sees mpv's separate window flicker over the overlay.
        h.set_option("terminal", "no");
        h.set_option("config", "no");
        h.set_option("vo", "libmpv");
        h.set_option("force-window", "no");
        h.set_option("idle", "yes");
        // Every launch opens paused on the database's place and waits for a
        // person to press play: an update, a restart or a start on a PC in an
        // empty room never plays on its own.
        h.set_option("pause", "yes");
        h.set_option("keep-open", "no");
        // The desktop's volume mixer shows this for the audio stream; mpv's own
        // default is the file's name, which says what is playing.
        h.set_option("title", "Shows");
        h.set_option(
            "hwdec",
            if cfg!(windows) {
                "no"
            } else {
                "auto-copy-safe"
            },
        );
        let r = unsafe { (h.api.initialize)(h.ctx) };
        if r < 0 {
            return Err(format!("mpv_initialize failed: {r}"));
        }
        Ok(h)
    }

    /// A core that plays sound alone, held paused. `options` go last, over the rest.
    pub fn sound_only(api: Arc<Api>, options: &[(&str, &str)]) -> Result<Handle, String> {
        let ctx = unsafe { (api.create)() };
        if ctx.is_null() {
            return Err("mpv_create returned null".into());
        }
        let h = Handle { api, ctx };
        for (name, value) in [
            ("terminal", "no"),
            ("config", "no"),
            ("vid", "no"),
            ("sid", "no"),
            ("force-window", "no"),
            ("audio-display", "no"),
            ("idle", "yes"),
            ("pause", "yes"),
            // At the end it stays, so the other device may go back in the episode.
            ("keep-open", "yes"),
            ("keep-open-pause", "no"),
            ("hr-seek", "yes"),
            // Its small changes of speed then sound like nothing at all, where mpv's own
            // stretching could be heard.
            ("audio-pitch-correction", "no"),
            // Read ahead: the file is on the NAS.
            ("cache", "yes"),
            ("demuxer-readahead-secs", "30"),
            ("title", "Shows, following"),
        ]
        .iter()
        .chain(options)
        {
            h.set_option(name, value);
        }
        let r = unsafe { (h.api.initialize)(h.ctx) };
        if r < 0 {
            return Err(format!("mpv_initialize failed: {r}"));
        }
        Ok(h)
    }

    pub fn set_option(&self, name: &str, value: &str) {
        if let (Ok(n), Ok(v)) = (CString::new(name), CString::new(value)) {
            unsafe { (self.api.set_option_string)(self.ctx, n.as_ptr(), v.as_ptr()) };
        }
    }

    pub fn set_property(&self, name: &str, value: &str) {
        if let (Ok(n), Ok(v)) = (CString::new(name), CString::new(value)) {
            let result =
                unsafe { (self.api.set_property_string)(self.ctx, n.as_ptr(), v.as_ptr()) };
            if result < 0 {
                log::warn!("mpv refused {name}={value}: {}", self.error_text(result));
            }
        }
    }

    pub fn get_property(&self, name: &str) -> Option<String> {
        let n = CString::new(name).ok()?;
        unsafe {
            let p = (self.api.get_property_string)(self.ctx, n.as_ptr());
            if p.is_null() {
                return None;
            }
            let s = CStr::from_ptr(p).to_string_lossy().into_owned();
            (self.api.free)(p as *mut c_void);
            Some(s)
        }
    }

    pub fn set_property_checked(&self, name: &str, value: &str) -> Result<(), String> {
        let name = CString::new(name).map_err(|e| e.to_string())?;
        let value = CString::new(value).map_err(|e| e.to_string())?;
        let result =
            unsafe { (self.api.set_property_string)(self.ctx, name.as_ptr(), value.as_ptr()) };
        if result < 0 {
            Err(format!("mpv rejected property update ({result})"))
        } else {
            Ok(())
        }
    }

    pub fn command_checked(&self, args: &[&str]) -> Result<(), String> {
        let strings: Vec<CString> = args
            .iter()
            .map(|s| CString::new(*s))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut pointers: Vec<*const c_char> = strings.iter().map(|s| s.as_ptr()).collect();
        pointers.push(std::ptr::null());
        let result = unsafe { (self.api.command)(self.ctx, pointers.as_ptr()) };
        if result < 0 {
            Err(format!("mpv rejected command ({result})"))
        } else {
            Ok(())
        }
    }

    /// Run an mpv command given as a NULL-terminated argument list.
    pub fn command(&self, args: &[&str]) {
        let cstrs: Vec<CString> = args.iter().filter_map(|a| CString::new(*a).ok()).collect();
        let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(null_mut());
        let result = unsafe { (self.api.command)(self.ctx, ptrs.as_ptr()) };
        if result < 0 {
            log::warn!("mpv refused {args:?}: {}", self.error_text(result));
        }
    }

    pub fn observe_property_string(&self, reply: u64, name: &str) {
        // MPV_FORMAT_STRING = 1
        if let Ok(n) = CString::new(name) {
            unsafe { (self.api.observe_property)(self.ctx, reply, n.as_ptr(), 1) };
        }
    }

    /// mpv's words for one of its error codes.
    pub fn error_text(&self, code: c_int) -> String {
        // A static string for any code, a known one or not.
        unsafe { CStr::from_ptr((self.api.error_string)(code)) }
            .to_string_lossy()
            .into_owned()
    }

    /// Have mpv send what it logs at `level` and above as events.
    pub fn request_log_messages(&self, level: &str) -> Result<(), String> {
        let level = CString::new(level).map_err(|e| e.to_string())?;
        match unsafe { (self.api.request_log_messages)(self.ctx, level.as_ptr()) } {
            r if r < 0 => Err(self.error_text(r)),
            _ => Ok(()),
        }
    }

    /// Block up to `timeout` seconds for the next event (negative = forever).
    /// The returned pointer is owned by mpv and valid until the next call on
    /// this thread.
    pub fn wait_event(&self, timeout: f64) -> *mut MpvEvent {
        unsafe { (self.api.wait_event)(self.ctx, timeout) }
    }

    /// Register for `name`'s hook: mpv sends `MPV_EVENT_HOOK` and waits until
    /// [`Handle::hook_continue`] is called with its id. `priority` orders this
    /// handler among others, lower first.
    pub fn hook_add(&self, reply: u64, name: &str, priority: i32) -> Result<(), String> {
        let n = CString::new(name).map_err(|e| e.to_string())?;
        let r = unsafe { (self.api.hook_add)(self.ctx, reply, n.as_ptr(), priority) };
        if r < 0 {
            Err(format!("mpv_hook_add({name}) failed: {r}"))
        } else {
            Ok(())
        }
    }

    /// Let the hook `id` go on. mpv requires exactly one call per hook event.
    pub fn hook_continue(&self, id: u64) {
        unsafe { (self.api.hook_continue)(self.ctx, id) };
    }

    /// Have `open` serve every address of `protocol`. It stays for the life of
    /// the program: mpv may still call it while the core shuts down.
    pub fn add_protocol(&self, protocol: &str, open: OpenFile) -> Result<(), String> {
        let name = CString::new(protocol).map_err(|e| e.to_string())?;
        let user = Box::into_raw(Box::new(open)) as *mut c_void;
        let r = unsafe { (self.api.stream_cb_add_ro)(self.ctx, name.as_ptr(), user, stream_open) };
        if r < 0 {
            Err(format!("mpv_stream_cb_add_ro({protocol}) failed: {r}"))
        } else {
            Ok(())
        }
    }

    pub fn wakeup(&self) {
        unsafe { (self.api.wakeup)(self.ctx) };
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { (self.api.terminate_destroy)(self.ctx) };
    }
}
