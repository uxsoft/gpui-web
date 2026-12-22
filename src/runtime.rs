//! CEF's process-wide state: the subprocess entry point, lazy
//! initialization, the external message pump on GPUI's executor, profiles
//! and shutdown.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use cef::args::Args;
use cef::*;
use futures::FutureExt as _;

use crate::types::{LogLevel, RemoteDebugging, RuntimeOptions};
use gpui::{App, WindowBackgroundAppearance};

/// How often CEF gets to run while browsers exist, whatever it asked for.
const SAFETY_TICK: Duration = Duration::from_millis(30);
/// And while it runs without browsers: CEF doesn't always ask for work
/// while it creates the first one.
const IDLE_TICK: Duration = Duration::from_millis(100);

/// How pages are shown, chosen once per process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Off-screen rendering into shared GPU textures.
    SharedTexture,
    /// Off-screen rendering into CPU buffers.
    Software,
    /// Chromium's own child window (Windows).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Windowed,
}

/// Runs a CEF subprocess (renderer, GPU, utility…) when this process is one,
/// returning its exit code. Call it first thing in `main`, before anything
/// else starts threads or opens files: in the browser process it reserves
/// fds 3 and 4 for the DevTools pipe when `devtools_pipe` is set.
pub fn handle_subprocess(devtools_pipe: bool) -> Option<i32> {
    // Outside an app bundle there is no framework: not a CEF subprocess
    // (those run from helper bundles), and no browser until the app runs
    // from a bundle.
    #[cfg(target_os = "macos")]
    if !crate::platform::macos::load_framework() {
        return None;
    }
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let mut app = crate::browser::app();
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if code >= 0 {
        return Some(code);
    }
    if devtools_pipe {
        reserve_devtools_pipe();
    }
    None
}

/// Reserves fds 3 and 4 for the DevTools pipe ([`RemoteDebugging::Pipe`]),
/// for apps that can't do it in [`handle_subprocess`] (because they replace
/// their process first). Call it before anything opens files or starts
/// threads. Does nothing off Unix.
pub fn reserve_devtools_pipe() {
    #[cfg(unix)]
    crate::devtools::reserve_pipe();
}

/// The window background the presenters need: transparent where the page
/// is composited under the window.
pub fn window_background() -> WindowBackgroundAppearance {
    if crate::platform::hole_punch_expected() {
        WindowBackgroundAppearance::Transparent
    } else {
        WindowBackgroundAppearance::Opaque
    }
}

enum State {
    Idle,
    Running,
    /// CEF couldn't start; `retryable` unless `CefInitialize` itself ran,
    /// which a process gets one go at.
    Failed {
        error: String,
        retryable: bool,
    },
    Stopped,
}

struct Runtime {
    options: RuntimeOptions,
    state: State,
    /// Browsers alive (created and not yet closed).
    live: Rc<Cell<usize>>,
    mode: Mode,
}

thread_local! {
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

thread_local! {
    /// How deep the thread is in CEF's message loop work: whatever CEF
    /// calls back from there runs with CEF on the stack.
    static IN_LOOP: Cell<u32> = const { Cell::new(0) };
}

/// Runs `f`, CEF's message loop work, noting that CEF is on the stack.
fn in_cef_loop<T>(f: impl FnOnce() -> T) -> T {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            IN_LOOP.with(|depth| depth.set(depth.get() - 1));
        }
    }
    IN_LOOP.with(|depth| depth.set(depth.get() + 1));
    let _leave = Leave;
    f()
}

/// Whether CEF's message loop work is on this thread's stack.
fn in_loop() -> bool {
    IN_LOOP.with(|depth| depth.get() > 0)
}

/// One turn of CEF's message loop.
fn pump_once() {
    in_cef_loop(do_message_loop_work);
}

/// Where CEF's "do work" requests go, from any thread.
static PUMP: OnceLock<async_channel::Sender<i64>> = OnceLock::new();

/// When `init` ran, for the first-frame log.
static INIT_AT: OnceLock<Instant> = OnceLock::new();

/// Logs, once, how long the first page frame took from `init`.
pub(crate) fn first_frame() {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
        && let Some(at) = INIT_AT.get()
    {
        tracing::info!(
            "first page frame {} ms after start",
            at.elapsed().as_millis()
        );
    }
}

pub(crate) fn schedule_pump(delay_ms: i64) {
    if let Some(pump) = PUMP.get() {
        pump.try_send(delay_ms).ok();
    }
}

/// Sets CEF up to start with the first web view, and starts the message
/// pump. Call once, from the main thread, at app start.
/// CEF's start blocks the main thread: call [`crate::keep_reading_display`]
/// when the first window opens.
pub fn init(options: RuntimeOptions, cx: &mut App) {
    INIT_AT.set(Instant::now()).ok();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if !crate::mallinfo_shim::verify() {
        tracing::error!(
            "the executable doesn't export gpui_web's mallinfo, so Chromium's memory dumps will crash \
             the app once its heap passes 2 GiB: link it with -Wl,--export-dynamic-symbol=mallinfo"
        );
    }
    let (tx, rx) = async_channel::unbounded::<i64>();
    if PUMP.set(tx).is_err() {
        tracing::warn!("gpui_web::init called twice");
        return;
    }
    let live = Rc::new(Cell::new(0));
    RUNTIME.with_borrow_mut(|runtime| {
        *runtime = Some(Runtime {
            options,
            state: State::Idle,
            live: live.clone(),
            mode: crate::platform::mode(),
        })
    });
    cx.spawn(async move |cx| {
        let mut due: Option<Instant> = None;
        loop {
            let wait = match due {
                Some(due) => Some(due.saturating_duration_since(Instant::now())),
                None if live.get() > 0 => Some(SAFETY_TICK),
                None if is_running() => Some(IDLE_TICK),
                None => None,
            };
            let request = match wait {
                Some(wait) if wait.is_zero() => None,
                Some(wait) => {
                    let mut timer = std::pin::pin!(cx.background_executor().timer(wait).fuse());
                    let mut recv = std::pin::pin!(rx.recv().fuse());
                    futures::select! {
                        request = recv => match request {
                            Ok(delay) => Some(delay),
                            Err(_) => return,
                        },
                        _ = timer => None,
                    }
                }
                None => match rx.recv().await {
                    Ok(delay) => Some(delay),
                    Err(_) => return,
                },
            };
            if let Some(delay) = request {
                let at = Instant::now() + Duration::from_millis(delay.max(0) as u64);
                due = Some(due.map_or(at, |due| due.min(at)));
                // Coalesce whatever else arrived.
                while let Ok(delay) = rx.try_recv() {
                    let at = Instant::now() + Duration::from_millis(delay.max(0) as u64);
                    due = Some(due.map_or(at, |due| due.min(at)));
                }
                if due.is_some_and(|due| due > Instant::now()) {
                    continue;
                }
            }
            due = None;
            if is_running() {
                pump_once();
            }
            crate::browser::run_deferred();
        }
    })
    .detach();
}

pub(crate) fn is_running() -> bool {
    RUNTIME.with_borrow(|r| matches!(r.as_ref().map(|r| &r.state), Some(State::Running)))
}

pub(crate) fn mode() -> Mode {
    RUNTIME.with_borrow(|r| r.as_ref().map_or(crate::platform::mode(), |r| r.mode))
}

pub(crate) fn download_dir() -> Option<PathBuf> {
    RUNTIME.with_borrow(|r| r.as_ref().and_then(|r| r.options.download_dir.clone()))
}

pub(crate) fn browser_created() {
    RUNTIME.with_borrow(|r| {
        if let Some(r) = r {
            r.live.set(r.live.get() + 1);
        }
    });
    schedule_pump(0);
}

pub(crate) fn browser_closed() {
    RUNTIME.with_borrow(|r| {
        if let Some(r) = r {
            r.live.set(r.live.get().saturating_sub(1));
        }
    });
}

/// Starts CEF if it isn't running yet.
pub(crate) fn ensure_started() -> Result<(), String> {
    let options = RUNTIME.with_borrow(|r| match r {
        None => Err("gpui_web::init wasn't called".to_string()),
        Some(r) => match &r.state {
            State::Running => Ok(None),
            State::Failed { error, .. } => Err(error.clone()),
            State::Stopped => Err("the browser engine has shut down".to_string()),
            State::Idle => Ok(Some((r.options.clone(), r.mode))),
        },
    })?;
    let Some((options, mode)) = options else {
        return Ok(());
    };
    let result = start(&options, mode);
    RUNTIME.with_borrow_mut(|r| {
        if let Some(r) = r {
            r.state = match &result {
                Ok(()) => State::Running,
                Err(failure) => State::Failed {
                    error: failure.error.clone(),
                    retryable: failure.retryable,
                },
            }
        }
    });
    match result {
        Ok(()) => {
            schedule_pump(0);
            Ok(())
        }
        Err(failure) => {
            tracing::error!("gpui_web: {}", failure.error);
            Err(failure.error)
        }
    }
}

/// Why CEF didn't start.
struct StartFailure {
    error: String,
    /// Whether starting again may work: `CefInitialize` didn't run.
    retryable: bool,
}

impl From<String> for StartFailure {
    fn from(error: String) -> Self {
        Self {
            error,
            retryable: true,
        }
    }
}

/// Why the browser engine couldn't start, if it couldn't.
pub fn engine_error() -> Option<String> {
    RUNTIME.with_borrow(|r| match r.as_ref().map(|r| &r.state) {
        Some(State::Failed { error, .. }) => Some(error.clone()),
        _ => None,
    })
}

/// Lets the next page try to start the browser engine again, after it
/// failed for a reason that may have passed (a cache directory it couldn't
/// create, say). False when a retry can't work: Chromium's own start
/// failed, and only a new process can try again.
pub fn retry_engine() -> bool {
    RUNTIME.with_borrow_mut(|r| {
        let Some(r) = r else { return false };
        match r.state {
            State::Failed {
                retryable: true, ..
            } => {
                r.state = State::Idle;
                true
            }
            State::Failed {
                retryable: false, ..
            }
            | State::Stopped => false,
            State::Idle | State::Running => true,
        }
    })
}

fn start(options: &RuntimeOptions, mode: Mode) -> Result<(), StartFailure> {
    #[cfg(target_os = "macos")]
    if !crate::platform::macos::framework_loaded() && !crate::platform::macos::load_framework() {
        return Err(
            String::from("The Chromium Embedded Framework isn't in the app bundle.").into(),
        );
    }
    // Selects CEF's API version; handle_subprocess already did, unless the
    // subprocesses run from another executable.
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    std::fs::create_dir_all(&options.root_cache_dir)
        .map_err(|e| format!("creating {}: {e}", options.root_cache_dir.display()))
        .map_err(StartFailure::from)?;
    let mut switches = crate::platform::switches(mode);
    switches.extend(remote_debugging_switches(
        options.remote_debugging,
        crate::devtools::pipe_reserved(),
    ));
    if options.system_dns {
        // Chromium's own DNS client. DNS-over-HTTPS, which Chromium turns on
        // by itself for well-known resolvers, is a preference read at start.
        disable_feature(&mut switches, "AsyncDns");
        turn_off_secure_dns(&options.root_cache_dir.join("Local State"));
    }
    crate::browser::set_switches(switches);
    crate::browser::set_allow_local_network(options.allow_local_network);

    let args = Args::new();
    let mut app = crate::browser::app();
    let settings = Settings {
        no_sandbox: 1,
        external_message_pump: 1,
        windowless_rendering_enabled: 1,
        root_cache_path: path_string(&options.root_cache_dir),
        cache_path: path_string(&options.root_cache_dir.join("Default")),
        persist_session_cookies: 1,
        user_agent_product: options
            .user_agent_product
            .as_deref()
            .map(CefString::from)
            .unwrap_or_default(),
        log_file: options
            .log_file
            .as_deref()
            .map(path_string)
            .unwrap_or_default(),
        log_severity: match options.log_level {
            LogLevel::Verbose => LogSeverity::VERBOSE,
            LogLevel::Info => LogSeverity::INFO,
            LogLevel::Warning => LogSeverity::WARNING,
            LogLevel::Error => LogSeverity::ERROR,
            LogLevel::Disabled => LogSeverity::DISABLE,
        },
        background_color: 0xffff_ffff,
        accept_language_list: accept_languages()
            .map(|l| CefString::from(l.as_str()))
            .unwrap_or_default(),
        // Chromium's crash handlers would fight the host app's.
        disable_signal_handlers: 1,
        ..crate::platform::settings()
    };
    let mut settings = settings;
    if let Some(path) = &options.subprocess_path {
        settings.browser_subprocess_path = path_string(path);
    }
    #[cfg(target_os = "macos")]
    crate::platform::macos::install_app_protocol();
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) != 1
    {
        return Err(StartFailure {
            error: "Chromium failed to start (CefInitialize)".into(),
            retryable: false,
        });
    }
    tracing::info!("CEF started ({mode:?})");
    Ok(())
}

/// The switches for `remote_debugging`: the pipe when it is, and can be
/// (`pipe_reserved`), else a port.
fn remote_debugging_switches(
    remote_debugging: RemoteDebugging,
    pipe_reserved: bool,
) -> Vec<(String, Option<String>)> {
    let transport = match remote_debugging {
        RemoteDebugging::Off => return Vec::new(),
        RemoteDebugging::Pipe if pipe_reserved => ("remote-debugging-pipe".into(), None),
        RemoteDebugging::Pipe | RemoteDebugging::Port => {
            ("remote-debugging-port".into(), Some("0".into()))
        }
    };
    vec![
        transport,
        // Remote debugging alone, whatever its transport, makes Chromium
        // tell every page it is automated (`navigator.webdriver`), and bot
        // checks such as Cloudflare's then never let a person through. Pages
        // a DevTools client drives say so themselves: `WebView::set_automated`.
        (
            "disable-blink-features".into(),
            Some("AutomationControlled".into()),
        ),
    ]
}

/// Adds `feature` to the `disable-features` switch: a second switch would
/// replace the first.
fn disable_feature(switches: &mut Vec<(String, Option<String>)>, feature: &str) {
    match switches
        .iter_mut()
        .find(|(name, _)| name == "disable-features")
    {
        Some((_, Some(features))) => {
            features.push(',');
            features.push_str(feature);
        }
        Some((_, value)) => *value = Some(feature.to_string()),
        None => switches.push(("disable-features".into(), Some(feature.to_string()))),
    }
}

/// Sets `dns_over_https.mode` to `off` in Chromium's local state at
/// `path`, before Chromium reads it.
fn turn_off_secure_dns(path: &Path) {
    let mut state = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(state @ serde_json::Value::Object(_)) => state,
            // Chromium starts over from a damaged file; so can this.
            _ => serde_json::json!({}),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => {
            tracing::warn!("reading {}: {e}", path.display());
            return;
        }
    };
    if state
        .pointer("/dns_over_https/mode")
        .and_then(|m| m.as_str())
        == Some("off")
    {
        return;
    }
    match state.get_mut("dns_over_https") {
        Some(serde_json::Value::Object(doh)) => {
            doh.insert("mode".into(), "off".into());
        }
        _ => state["dns_over_https"] = serde_json::json!({ "mode": "off" }),
    }
    if let Err(e) = std::fs::write(path, state.to_string()) {
        tracing::warn!("writing {}: {e}", path.display());
    }
}

/// The languages pages are asked for, from the POSIX locale (e.g.
/// `cs_CZ.UTF-8` → `cs-CZ,cs,en-US,en`); Chromium's own default otherwise.
fn accept_languages() -> Option<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()))?;
    accept_languages_for(&locale)
}

fn accept_languages_for(locale: &str) -> Option<String> {
    let tag = locale.split(['.', '@']).next()?.replace('_', "-");
    if tag.is_empty() || tag == "C" || tag == "POSIX" {
        return None;
    }
    let mut languages = vec![tag.clone()];
    if let Some((language, _)) = tag.split_once('-') {
        languages.push(language.to_string());
    }
    for fallback in ["en-US", "en"] {
        if !languages.iter().any(|l| l == fallback) {
            languages.push(fallback.to_string());
        }
    }
    Some(languages.join(","))
}

fn path_string(path: &Path) -> CefString {
    CefString::from(path.to_string_lossy().as_ref())
}

/// Closes every browser, letting each save its state, then stops CEF.
/// Blocks for up to `timeout`; call it when the app quits.
///
/// A quit that CEF's own message loop brings about (macOS delivers "Quit
/// & Reopen" and other quit events from inside it) leaves CEF as it is:
/// CEF can't be pumped or shut down from inside itself, and the process
/// is exiting anyway.
pub fn shutdown(timeout: Duration) {
    if !is_running() {
        return;
    }
    if in_loop() {
        tracing::warn!("quit from inside CEF's message loop: leaving CEF to the exit");
        stop();
        return;
    }
    crate::browser::close_all();
    let deadline = Instant::now() + timeout;
    let live = RUNTIME.with_borrow(|r| r.as_ref().map(|r| r.live.clone()));
    while live.as_ref().is_some_and(|l| l.get() > 0) && Instant::now() < deadline {
        pump_once();
        std::thread::sleep(Duration::from_millis(5));
    }
    // A few more turns let CEF release what the closed browsers held.
    for _ in 0..10 {
        pump_once();
        std::thread::sleep(Duration::from_millis(2));
    }
    crate::browser::run_deferred();
    crate::browser::forget_all();
    forget_profiles();
    stop();
    cef::shutdown();
}

/// Marks the runtime stopped: the pump does no more work.
fn stop() {
    RUNTIME.with_borrow_mut(|r| {
        if let Some(r) = r {
            r.state = State::Stopped;
        }
    });
}

/// A browsing profile: cookies, storage and cache, kept in its own
/// directory under the runtime's `root_cache_dir`, or the runtime's default
/// profile.
#[derive(Clone)]
pub struct Profile(Rc<ProfileInner>);

struct ProfileInner {
    dir: Option<PathBuf>,
    context: RefCell<Option<RequestContext>>,
}

thread_local! {
    /// Every profile, so their request contexts go before CEF does.
    static PROFILES: RefCell<Vec<std::rc::Weak<ProfileInner>>> = const { RefCell::new(Vec::new()) };
}

/// Drops every profile's request context: CEF objects released after
/// `cef::shutdown` crash.
fn forget_profiles() {
    let profiles: Vec<_> = PROFILES
        .with_borrow_mut(|profiles| profiles.drain(..).filter_map(|p| p.upgrade()).collect());
    for profile in profiles {
        if let Ok(mut context) = profile.context.try_borrow_mut() {
            context.take();
        }
    }
}

impl Profile {
    /// A profile kept in `dir`, which must be inside `root_cache_dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_dir(Some(dir.into()))
    }

    /// The runtime's default profile.
    pub fn default_profile() -> Self {
        Self::with_dir(None)
    }

    fn with_dir(dir: Option<PathBuf>) -> Self {
        let inner = Rc::new(ProfileInner {
            dir,
            context: RefCell::new(None),
        });
        PROFILES.with_borrow_mut(|profiles| {
            profiles.retain(|p| p.strong_count() > 0);
            profiles.push(Rc::downgrade(&inner));
        });
        Self(inner)
    }

    pub fn dir(&self) -> Option<&Path> {
        self.0.dir.as_deref()
    }

    pub(crate) fn context(&self) -> Option<RequestContext> {
        let dir = self.0.dir.as_ref()?;
        if !is_running() {
            return None;
        }
        let mut context = self.0.context.borrow_mut();
        if context.is_none() {
            std::fs::create_dir_all(dir).ok();
            let settings = RequestContextSettings {
                cache_path: path_string(dir),
                persist_session_cookies: 1,
                ..Default::default()
            };
            *context = request_context_create_context(Some(&settings), None);
        }
        context.clone()
    }
}

impl PartialEq for Profile {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
mod tests {
    /// Puts a runtime in `state` on this thread, without CEF.
    fn set_runtime(state: super::State) {
        super::RUNTIME.with_borrow_mut(|r| {
            *r = Some(super::Runtime {
                options: crate::types::RuntimeOptions {
                    root_cache_dir: std::env::temp_dir(),
                    download_dir: None,
                    remote_debugging: crate::types::RemoteDebugging::Off,
                    log_level: crate::types::LogLevel::Warning,
                    log_file: None,
                    user_agent_product: None,
                    system_dns: false,
                    allow_local_network: false,
                    subprocess_path: None,
                },
                state,
                live: Default::default(),
                mode: crate::platform::mode(),
            })
        })
    }

    #[test]
    fn a_quit_from_inside_cef_leaves_cef_alone() {
        use super::{RUNTIME, State, in_cef_loop, in_loop, is_running, shutdown};
        set_runtime(State::Running);
        assert!(!in_loop());
        // CEF isn't initialized here: shutting it down or pumping it would
        // crash the test.
        in_cef_loop(|| {
            assert!(in_loop());
            in_cef_loop(|| assert!(in_loop()));
            assert!(in_loop());
            shutdown(std::time::Duration::from_secs(1));
        });
        assert!(!in_loop());
        assert!(!is_running());
        assert!(RUNTIME.with_borrow(|r| matches!(r.as_ref().unwrap().state, State::Stopped)));
        RUNTIME.with_borrow_mut(|r| *r = None);
    }

    #[test]
    fn a_failed_engine_can_retry_unless_chromium_itself_failed() {
        use super::{RUNTIME, State, engine_error, retry_engine};
        let set = set_runtime;
        let state = || RUNTIME.with_borrow(|r| matches!(r.as_ref().unwrap().state, State::Idle));
        assert_eq!(engine_error(), None);
        set(State::Failed {
            error: "creating /x: denied".into(),
            retryable: true,
        });
        assert_eq!(engine_error().as_deref(), Some("creating /x: denied"));
        assert!(retry_engine());
        assert!(state());
        assert_eq!(engine_error(), None);
        set(State::Failed {
            error: "Chromium failed to start (CefInitialize)".into(),
            retryable: false,
        });
        assert!(!retry_engine());
        assert!(engine_error().is_some());
        RUNTIME.with_borrow_mut(|r| *r = None);
    }

    use super::{
        accept_languages_for, disable_feature, remote_debugging_switches, turn_off_secure_dns,
    };
    use crate::types::RemoteDebugging;

    #[test]
    fn secure_dns_is_turned_off_in_the_local_state() {
        let dir = std::env::temp_dir().join(format!("gpui_web_dns_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Local State");
        let read = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
        };
        turn_off_secure_dns(&path);
        assert_eq!(
            read(),
            serde_json::json!({ "dns_over_https": { "mode": "off" } })
        );
        std::fs::write(
            &path,
            r#"{"profile":{"x":1},"dns_over_https":{"mode":"automatic","templates":""}}"#,
        )
        .unwrap();
        turn_off_secure_dns(&path);
        assert_eq!(
            read(),
            serde_json::json!({
                "profile": { "x": 1 },
                "dns_over_https": { "mode": "off", "templates": "" },
            })
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remote_debugging_never_marks_pages_automated() {
        let not_automated = (
            "disable-blink-features".to_string(),
            Some("AutomationControlled".to_string()),
        );
        let pipe = ("remote-debugging-pipe".to_string(), None);
        let port = ("remote-debugging-port".to_string(), Some("0".to_string()));
        assert_eq!(
            remote_debugging_switches(RemoteDebugging::Pipe, true),
            vec![pipe, not_automated.clone()]
        );
        // Without its fds, the pipe falls back to a port.
        for (option, reserved) in [
            (RemoteDebugging::Pipe, false),
            (RemoteDebugging::Port, true),
            (RemoteDebugging::Port, false),
        ] {
            assert_eq!(
                remote_debugging_switches(option, reserved),
                vec![port.clone(), not_automated.clone()]
            );
        }
        assert_eq!(
            remote_debugging_switches(RemoteDebugging::Off, true),
            vec![]
        );
    }

    #[test]
    fn features_join_the_one_disable_switch() {
        let mut switches = vec![
            ("no-startup-window".to_string(), None),
            (
                "disable-features".to_string(),
                Some("Translate".to_string()),
            ),
        ];
        disable_feature(&mut switches, "AsyncDns");
        assert_eq!(
            switches[1],
            ("disable-features".into(), Some("Translate,AsyncDns".into()))
        );
        let mut switches = Vec::new();
        disable_feature(&mut switches, "AsyncDns");
        assert_eq!(
            switches,
            vec![("disable-features".into(), Some("AsyncDns".into()))]
        );
    }

    #[test]
    fn pages_get_the_systems_languages() {
        assert_eq!(
            accept_languages_for("cs_CZ.UTF-8").as_deref(),
            Some("cs-CZ,cs,en-US,en")
        );
        assert_eq!(
            accept_languages_for("en_US.UTF-8").as_deref(),
            Some("en-US,en")
        );
        assert_eq!(accept_languages_for("de").as_deref(), Some("de,en-US,en"));
        assert_eq!(accept_languages_for("C.UTF-8"), None);
    }
}
