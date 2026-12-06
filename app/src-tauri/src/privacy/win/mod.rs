//! The Windows host for screen privacy.
//!
//! One dedicated thread ("privacy-overlays") owns every overlay window, the
//! selection surface, the WinEvent hooks and the timers, and runs a normal
//! message loop. Other threads talk to it through `Cmd`s (a channel plus a
//! posted wake-up message) and hear back through `HostEvent`s; it never calls
//! into the service, so it can't deadlock with the service lock.
//!
//! Tracking ("WindowTrackingService") is event-driven: out-of-context WinEvent
//! hooks (no code runs inside other apps) report foreground changes,
//! minimize/restore, cloaking (virtual desktops), and — per protected process
//! only — move/resize/show/hide/destroy. A 500 ms reconcile pass re-checks
//! every target in case an event was missed, and is cheap when nothing moved.

mod capture;
mod discovery;
mod overlay;
mod select;
#[cfg(test)]
mod tests;

use super::geometry::{self, Rect};
use super::session::{Look, OverlayHost, SelectMode, SessionId, Target};
use super::settings::RenderMode;
use super::targets;
use super::{HostEvent, Platform, RunningApp, WindowChoice};
use discovery::{Process, hwnd, to_isize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, GetForegroundWindow, GetMessageW,
    IsWindow, IsWindowVisible, KillTimer, MSG, OBJID_WINDOW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetTimer, TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::w;

const WM_CMD: u32 = WM_APP + 1;
const WM_CAPTURED: u32 = WM_APP + 2;
const TIMER_RECONCILE: usize = 1;
const TIMER_BLUR: usize = 2;
const RECONCILE_MS: u32 = 500;
/// How often a blurred overlay refreshes its frosted image.
const BLUR_REFRESH_MS: u32 = 1000;
const PBT_APMRESUMESUSPEND: usize = 0x7;
const PBT_APMRESUMEAUTOMATIC: usize = 0x12;
/// Blur tint: how far frosted pixels are pulled toward the overlay color.
const TINT_AMOUNT: u8 = 110;

enum Cmd {
    Cover { id: SessionId, target: Target, look: Look, reply: SyncSender<Result<(), String>> },
    Uncover(SessionId),
    Dispose(SessionId),
    SetLook(SessionId, Look),
    Select { mode: SelectMode, reply: SyncSender<Result<(), String>> },
    EndSelection,
    Watch(Vec<String>),
    Shutdown,
    /// Tests: run queued closures on this thread.
    #[cfg(test)]
    Probe,
}

struct Tracked {
    target: Target,
    /// Keeps the target's process id from being reused while we watch it.
    process: Option<Process>,
    overlay: Option<isize>,
    look: Look,
    /// Last frame the overlay was placed at.
    frame: Option<Rect>,
    /// Bumped whenever a capture result would be stale (look changed,
    /// unlocked), so late results are dropped.
    generation: u64,
    capture_busy: bool,
    blur_failed: bool,
}

impl Tracked {
    fn target_hwnd(&self) -> Option<HWND> {
        match &self.target {
            Target::Window { identity, .. } => Some(hwnd(identity.hwnd)),
            Target::Region { .. } => None,
        }
    }
    fn pid(&self) -> Option<u32> {
        match &self.target {
            Target::Window { identity, .. } => Some(identity.pid),
            Target::Region { .. } => None,
        }
    }
}

struct Ui {
    controller: isize,
    cmds: Receiver<Cmd>,
    sessions: HashMap<SessionId, Tracked>,
    /// Per-process hooks: (hooks, number of sessions in that process).
    proc_hooks: HashMap<u32, (Vec<isize>, usize)>,
    global_hooks: Vec<isize>,
    show_hook: Option<isize>,
    /// Registered executables, lower-cased.
    watch: Vec<String>,
    capture_tx: Sender<capture::Job>,
    captured: Receiver<capture::Done>,
    foreground: Option<SessionId>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static EVENTS: RefCell<Option<Sender<HostEvent>>> = const { RefCell::new(None) };
}

/// Runs `f` on the thread's state. Returns `None` if it's unavailable
/// (shutting down, or re-entered from inside another borrow, in which case
/// the 500 ms reconcile catches up). Never call anything that can dispatch a
/// message to our own windows from inside `f`.
fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

pub(super) fn emit(ev: HostEvent) {
    EVENTS.with(|e| {
        if let Ok(e) = e.try_borrow() {
            if let Some(tx) = e.as_ref() {
                let _ = tx.send(ev);
            }
        }
    });
}

pub struct WinHost {
    cmds: Mutex<Sender<Cmd>>,
    controller: isize,
}

impl WinHost {
    pub fn start(events: Sender<HostEvent>) -> Arc<WinHost> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("privacy-overlays".into())
            .spawn(move || ui_thread(events, cmd_rx, ready_tx));
        let controller = if spawned.is_ok() { ready_rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0) } else { 0 };
        Arc::new(WinHost { cmds: Mutex::new(cmd_tx), controller })
    }

    fn send(&self, cmd: Cmd) -> bool {
        if self.controller == 0 {
            return false;
        }
        let sent = self.cmds.lock().unwrap_or_else(|e| e.into_inner()).send(cmd).is_ok();
        sent && unsafe { PostMessageW(Some(hwnd(self.controller)), WM_CMD, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    fn call(&self, make: impl FnOnce(SyncSender<Result<(), String>>) -> Cmd) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.send(make(tx)) {
            return Err("The privacy overlay service isn't running.".into());
        }
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| Err("The privacy overlay service didn't respond.".into()))
    }
}

impl OverlayHost for WinHost {
    fn cover(&self, id: SessionId, target: &Target, look: &Look) -> Result<(), String> {
        let r = self.call(|reply| Cmd::Cover { id, target: target.clone(), look: look.clone(), reply });
        if r.is_err() {
            // Don't leave a half-made overlay behind a reported failure.
            self.send(Cmd::Dispose(id));
        }
        r
    }
    fn uncover(&self, id: SessionId) {
        self.send(Cmd::Uncover(id));
    }
    fn dispose(&self, id: SessionId) {
        self.send(Cmd::Dispose(id));
    }
    fn set_look(&self, id: SessionId, look: &Look) {
        self.send(Cmd::SetLook(id, look.clone()));
    }
}

impl Platform for WinHost {
    fn unsupported_reason(&self) -> Option<String> {
        (self.controller == 0).then(|| "Screen privacy couldn't start its overlay service.".to_string())
    }
    fn start_selection(&self, mode: SelectMode) -> Result<(), String> {
        self.call(|reply| Cmd::Select { mode, reply })
    }
    fn end_selection(&self) {
        self.send(Cmd::EndSelection);
    }
    fn list_windows(&self) -> Vec<WindowChoice> {
        discovery::list()
    }
    fn running_apps(&self) -> Vec<RunningApp> {
        discovery::running_apps()
    }
    fn resolve_window(&self, h: isize) -> Result<Target, String> {
        discovery::resolve(h)
    }
    fn watch_executables(&self, exes: Vec<String>) {
        self.send(Cmd::Watch(exes));
    }
    fn system_idle_ms(&self) -> u64 {
        discovery::system_idle_ms()
    }
    fn shutdown(&self) {
        self.send(Cmd::Shutdown);
    }
}

fn ui_thread(events: Sender<HostEvent>, cmds: Receiver<Cmd>, ready: Sender<isize>) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let instance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(controller_proc),
        hInstance: instance.into(),
        lpszClassName: w!("ClipetPrivacyController"),
        ..Default::default()
    };
    // A hidden top-level window (not message-only) so it also receives
    // display-change and power broadcasts.
    let controller = unsafe {
        RegisterClassExW(&wc);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("ClipetPrivacyController"),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    };
    let Ok(controller) = controller else {
        let _ = ready.send(0);
        return;
    };
    let (capture_tx, capture_rx) = mpsc::channel::<capture::Job>();
    let (done_tx, done_rx) = mpsc::channel::<capture::Done>();
    let notify = to_isize(controller);
    let _ = std::thread::Builder::new()
        .name("privacy-capture".into())
        .spawn(move || capture::worker(capture_rx, done_tx, notify, WM_CAPTURED));

    EVENTS.with(|e| *e.borrow_mut() = Some(events));
    let global_hooks = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ]
    .into_iter()
    .filter_map(|(a, b)| hook(a, b, 0))
    .collect();
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            controller: to_isize(controller),
            cmds,
            sessions: HashMap::new(),
            proc_hooks: HashMap::new(),
            global_hooks,
            show_hook: None,
            watch: vec![],
            capture_tx,
            captured: done_rx,
            foreground: None,
        })
    });
    unsafe {
        SetTimer(Some(controller), TIMER_RECONCILE, RECONCILE_MS, None);
        SetTimer(Some(controller), TIMER_BLUR, BLUR_REFRESH_MS, None);
    }
    let _ = ready.send(to_isize(controller));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn hook(min: u32, max: u32, pid: u32) -> Option<isize> {
    let h = unsafe {
        SetWinEventHook(min, max, None, Some(on_event), pid, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)
    };
    (!h.is_invalid()).then_some(h.0 as isize)
}

fn unhook(h: isize) {
    unsafe {
        let _ = UnhookWinEvent(HWINEVENTHOOK(h as *mut std::ffi::c_void));
    }
}

unsafe extern "system" fn controller_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CMD => {
            while let Some(cmd) = with_ui(|u| u.cmds.try_recv().ok()).flatten() {
                handle(cmd);
            }
            LRESULT(0)
        }
        WM_CAPTURED => {
            captured();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_RECONCILE => {
            reconcile();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_BLUR => {
            let ids = with_ui(|u| u.sessions.keys().copied().collect::<Vec<_>>()).unwrap_or_default();
            ids.into_iter().for_each(schedule_capture);
            LRESULT(0)
        }
        // Monitors added/removed, resolution or scaling changed, resumed
        // from sleep: put every overlay back where it belongs.
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
            resync_all();
            unsafe { DefWindowProcW(h, msg, wp, lp) }
        }
        WM_POWERBROADCAST => {
            if wp.0 == PBT_APMRESUMEAUTOMATIC || wp.0 == PBT_APMRESUMESUSPEND {
                resync_all();
            }
            LRESULT(1)
        }
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

fn handle(cmd: Cmd) {
    match cmd {
        Cmd::Cover { id, target, look, reply } => {
            let r = cover(id, target, look);
            let _ = reply.send(r);
        }
        Cmd::Uncover(id) => uncover(id),
        Cmd::Dispose(id) => dispose(id),
        Cmd::SetLook(id, look) => set_look(id, look),
        Cmd::Select { mode, reply } => {
            let _ = reply.send(select::start(mode));
        }
        Cmd::EndSelection => {
            if select::active() {
                if let Some(f) = select::foreground_before() {
                    unsafe {
                        let _ = SetForegroundWindow(hwnd(f));
                    }
                }
                select::end();
            }
        }
        Cmd::Watch(exes) => watch(exes),
        Cmd::Shutdown => shutdown(),
        #[cfg(test)]
        Cmd::Probe => {
            let probes: Vec<_> = tests::PROBES.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
            probes.into_iter().for_each(|p| p());
        }
    }
}

fn cover(id: SessionId, target: Target, look: Look) -> Result<(), String> {
    if with_ui(|u| u.sessions.get(&id).and_then(|t| t.overlay)).flatten().is_some() {
        return Ok(()); // already covered
    }
    let (process, topmost) = match &target {
        Target::Window { identity, .. } => (Some(discovery::revalidate(identity)?), false),
        Target::Region { rect } => {
            if geometry::visible_area(rect, &discovery::monitors()) == 0 {
                return Err("That region isn't on any screen right now.".into());
            }
            (None, true)
        }
    };
    let ov = overlay::create(id, topmost, look.color)?;
    let frame = match &target {
        Target::Window { identity, .. } => overlay::place(ov, hwnd(identity.hwnd)),
        Target::Region { rect } => {
            overlay::place_region(ov, *rect);
            Some(*rect)
        }
    };
    unsafe {
        // Paint now, synchronously: the overlay is opaque before we report
        // success.
        let _ = UpdateWindow(ov);
    }
    let target_showing = match &target {
        Target::Window { identity, .. } => discovery::is_showing(hwnd(identity.hwnd)),
        Target::Region { .. } => true,
    };
    if target_showing && !unsafe { IsWindowVisible(ov).as_bool() } {
        overlay::destroy(ov);
        return Err("Windows didn't show the privacy overlay.".into());
    }

    let pid = match &target {
        Target::Window { identity, .. } => Some(identity.pid),
        Target::Region { .. } => None,
    };
    let target_h = match &target {
        Target::Window { identity, .. } => Some(identity.hwnd),
        Target::Region { .. } => None,
    };
    let is_region = target_h.is_none();
    let wants_blur = look.render == RenderMode::Blur;
    let existing = with_ui(|u| {
        let t = u.sessions.entry(id).or_insert(Tracked {
            target,
            process: None,
            overlay: None,
            look: look.clone(),
            frame: None,
            generation: 0,
            capture_busy: false,
            blur_failed: false,
        });
        let fresh = t.process.is_none() && !is_region;
        t.process = process;
        t.overlay = Some(to_isize(ov));
        t.look = look;
        t.frame = frame;
        t.generation += 1;
        t.blur_failed = false;
        fresh
    });
    if existing.is_none() {
        overlay::destroy(ov);
        return Err("The privacy overlay service is shutting down.".into());
    }
    if existing == Some(true) {
        if let Some(pid) = pid {
            add_proc_hook(pid);
        }
    }
    if wants_blur {
        if is_region {
            emit(HostEvent::RenderFellBack(
                id,
                "Blur is available for windows. Screen regions use blackout, because blurring a region would require hiding the overlay from Windows screen capture.".into(),
            ));
        } else {
            schedule_capture(id);
        }
    }

    // Keyboard: if the protected window had the keyboard (it was the
    // foreground window, before any selection surface), move it to the
    // overlay, which ignores typing. Otherwise give it back to where it was.
    let fg_before = select::foreground_before().or_else(|| Some(to_isize(unsafe { GetForegroundWindow() })));
    unsafe {
        if target_h.is_some() && fg_before == target_h {
            let _ = SetForegroundWindow(ov);
        } else if select::active() {
            if let Some(f) = fg_before {
                let _ = SetForegroundWindow(hwnd(f));
            }
        }
    }
    select::end();
    Ok(())
}

fn uncover(id: SessionId) {
    let taken = with_ui(|u| {
        let t = u.sessions.get_mut(&id)?;
        t.generation += 1;
        t.frame = None;
        t.capture_busy = false;
        Some((t.overlay.take(), t.target_hwnd()))
    })
    .flatten();
    if let Some((ov, target)) = taken {
        let had_focus = ov.is_some_and(|o| unsafe { GetForegroundWindow() } == hwnd(o));
        if let Some(o) = ov {
            overlay::destroy(hwnd(o));
        }
        // Hand the keyboard back to the window that was underneath.
        if let (true, Some(t)) = (had_focus, target) {
            unsafe {
                let _ = SetForegroundWindow(t);
            }
        }
    }
}

fn dispose(id: SessionId) {
    let removed = with_ui(|u| u.sessions.remove(&id)).flatten();
    if let Some(t) = removed {
        if let Some(o) = t.overlay {
            overlay::destroy(hwnd(o));
        }
        if let Some(pid) = t.pid() {
            remove_proc_hook(pid);
        }
        // `t.process` drops here, closing the process handle.
    }
}

fn set_look(id: SessionId, look: Look) {
    let info = with_ui(|u| {
        let t = u.sessions.get_mut(&id)?;
        t.look = look.clone();
        t.generation += 1;
        t.blur_failed = false;
        t.capture_busy = false;
        Some((t.overlay, t.target_hwnd().is_none()))
    })
    .flatten();
    let Some((ov, is_region)) = info else { return };
    if let Some(o) = ov {
        overlay::set_paint(hwnd(o), look.color, Some(None));
    }
    if look.render == RenderMode::Blur {
        if is_region {
            emit(HostEvent::RenderFellBack(id, "Screen regions use blackout.".into()));
        } else {
            schedule_capture(id);
        }
    }
}

fn add_proc_hook(pid: u32) {
    let exists = with_ui(|u| {
        if let Some(e) = u.proc_hooks.get_mut(&pid) {
            e.1 += 1;
            true
        } else {
            false
        }
    })
    .unwrap_or(true);
    if exists {
        return;
    }
    let hooks: Vec<isize> = [
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    ]
    .into_iter()
    .filter_map(|(a, b)| hook(a, b, pid))
    .collect();
    with_ui(|u| u.proc_hooks.insert(pid, (hooks, 1)));
}

fn remove_proc_hook(pid: u32) {
    let drop_hooks = with_ui(|u| {
        let e = u.proc_hooks.get_mut(&pid)?;
        e.1 = e.1.saturating_sub(1);
        if e.1 == 0 { u.proc_hooks.remove(&pid).map(|e| e.0) } else { None }
    })
    .flatten();
    drop_hooks.into_iter().flatten().for_each(unhook);
}

/// The window closed, or its handle/process no longer matches: release
/// everything and tell the service.
fn gone(id: SessionId) {
    dispose(id);
    emit(HostEvent::TargetGone(id));
}

fn session_for(target: HWND) -> Option<SessionId> {
    let key = to_isize(target);
    with_ui(|u| {
        u.sessions
            .iter()
            .find(|(_, t)| matches!(&t.target, Target::Window { identity, .. } if identity.hwnd == key))
            .map(|(id, _)| *id)
    })
    .flatten()
}

/// Brings one session's overlay in line with its target.
fn sync(id: SessionId) {
    let info = with_ui(|u| {
        let t = u.sessions.get(&id)?;
        let alive = t.process.as_ref().map(|p| !p.exited()).unwrap_or(true);
        Some((t.target.clone(), t.overlay, alive, t.frame))
    })
    .flatten();
    let Some((target, ov, alive, last_frame)) = info else { return };
    let Target::Window { identity, .. } = target else { return };
    let h = hwnd(identity.hwnd);
    let same_owner = discovery::pid_of(h) == identity.pid;
    if !alive || !unsafe { IsWindow(Some(h)).as_bool() } || !same_owner {
        gone(id);
        return;
    }
    let Some(o) = ov else { return };
    let frame = overlay::place(hwnd(o), h);
    if frame != last_frame {
        with_ui(|u| {
            if let Some(t) = u.sessions.get_mut(&id) {
                t.frame = frame;
            }
        });
        if frame.is_some_and(|f| last_frame.is_none_or(|l| (l.w, l.h) != (f.w, f.h))) {
            schedule_capture(id);
        }
    }
}

fn resync_all() {
    let all = with_ui(|u| {
        u.sessions
            .iter()
            .map(|(id, t)| (*id, t.overlay, match &t.target {
                Target::Region { rect } => Some(*rect),
                _ => None,
            }))
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    for (id, ov, region) in all {
        match (region, ov) {
            // Windows moves windows off a monitor that disappears; a region
            // stays at its desktop coordinates.
            (Some(r), Some(o)) => overlay::place_region(hwnd(o), r),
            (Some(_), None) => {}
            (None, _) => sync(id),
        }
    }
}

fn reconcile() {
    let ids = with_ui(|u| {
        u.sessions.iter().filter(|(_, t)| t.target_hwnd().is_some()).map(|(id, _)| *id).collect::<Vec<_>>()
    })
    .unwrap_or_default();
    ids.into_iter().for_each(sync);
}

fn foreground(fg: HWND) {
    let ids = with_ui(|u| {
        u.sessions.iter().filter(|(_, t)| t.overlay.is_some() && t.target_hwnd().is_some()).map(|(id, _)| *id).collect::<Vec<_>>()
    })
    .unwrap_or_default();
    ids.into_iter().for_each(sync);
    let fg_session = session_for(fg);
    let changed = with_ui(|u| {
        let changed = u.foreground != fg_session;
        u.foreground = fg_session;
        changed
    })
    .unwrap_or(false);
    if changed {
        emit(HostEvent::Foreground(fg_session));
    }
    // A locked window was activated (Alt+Tab, taskbar): try to move the
    // keyboard to its overlay. Windows only allows this when Clipet may set
    // the foreground window; see docs for when it can't.
    if let Some(id) = fg_session {
        if let Some(Some(o)) = with_ui(|u| u.sessions.get(&id).and_then(|t| t.overlay)) {
            unsafe {
                let _ = SetForegroundWindow(hwnd(o));
            }
        }
    }
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, h: HWND, obj: i32, child: i32, _: u32, _: u32) {
    if h.is_invalid() {
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        foreground(h);
        return;
    }
    if obj != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    match (event, session_for(h)) {
        (EVENT_OBJECT_DESTROY, Some(id)) => gone(id),
        (EVENT_OBJECT_SHOW, None) => rule_check(h),
        (_, Some(id)) => sync(id),
        _ => {}
    }
}

/// Queues one capture for a blurred, visible window overlay (at most one in
/// flight per session). Paused while minimized/hidden: nothing is captured.
fn schedule_capture(id: SessionId) {
    with_ui(|u| {
        let t = u.sessions.get_mut(&id)?;
        if t.capture_busy || t.blur_failed || t.look.render != RenderMode::Blur || t.overlay.is_none() {
            return None;
        }
        let target = t.target_hwnd()?;
        let frame = t.frame?;
        if !discovery::is_showing(target) {
            return None;
        }
        let (r, g, b) = t.look.color;
        let job = capture::Job {
            id,
            generation: t.generation,
            target: to_isize(target),
            frame,
            strength: t.look.blur_strength,
            tint: (r, g, b, TINT_AMOUNT),
        };
        t.capture_busy = u.capture_tx.send(job).is_ok();
        Some(())
    });
}

fn captured() {
    loop {
        let Some(Some(done)) = with_ui(|u| u.captured.try_recv().ok()) else { return };
        #[cfg(debug_assertions)]
        eprintln!("privacy: capture for session {} took {} ms", done.id, done.millis);
        let apply = with_ui(|u| {
            let t = u.sessions.get_mut(&done.id)?;
            if done.generation != t.generation {
                return None; // stale: the look changed or it was unlocked
            }
            t.capture_busy = false;
            let ov = t.overlay?;
            let color = t.look.color;
            match &done.result {
                Err((true, _)) => t.blur_failed = true,
                _ => {}
            }
            Some((ov, color))
        })
        .flatten();
        let Some((ov, color)) = apply else { continue };
        match done.result {
            Ok(frosted) => overlay::set_paint(hwnd(ov), color, Some(Some(frosted))),
            Err((true, reason)) => {
                overlay::set_paint(hwnd(ov), color, Some(None));
                emit(HostEvent::RenderFellBack(done.id, format!("Blur isn't available here ({reason}), so blackout is used.")));
            }
            // Transient: keep whatever is showing (last frosted frame or solid).
            Err((false, _)) => {}
        }
    }
}

fn watch(exes: Vec<String>) {
    let lower: Vec<String> = exes.iter().map(|e| e.to_lowercase()).collect();
    let (old_hook, need_hook) = with_ui(|u| {
        u.watch = lower.clone();
        (if lower.is_empty() { u.show_hook.take() } else { None }, !lower.is_empty() && u.show_hook.is_none())
    })
    .unwrap_or((None, false));
    if let Some(h) = old_hook {
        unhook(h);
    }
    if need_hook {
        let h = hook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, 0);
        with_ui(|u| u.show_hook = h);
    }
    if !lower.is_empty() {
        for h in discovery::top_level_windows() {
            rule_check(h);
        }
    }
}

/// A window appeared: is it a registered application's?
fn rule_check(h: HWND) {
    let watching = with_ui(|u| !u.watch.is_empty()).unwrap_or(false);
    if !watching || !discovery::facts_ok(h, targets::Purpose::RuleMatch) {
        return;
    }
    let Ok((identity, _p)) = discovery::identify(h) else { return };
    let exe = identity.exe.to_lowercase();
    if with_ui(|u| u.watch.contains(&exe)).unwrap_or(false) {
        emit(HostEvent::RuleWindow(identity, discovery::title(h)));
    }
}

fn shutdown() {
    select::end();
    let (ids, hooks, controller) = with_ui(|u| {
        let mut hooks: Vec<isize> = u.global_hooks.drain(..).collect();
        hooks.extend(u.show_hook.take());
        hooks.extend(u.proc_hooks.drain().flat_map(|(_, (h, _))| h));
        (u.sessions.keys().copied().collect::<Vec<_>>(), hooks, u.controller)
    })
    .unwrap_or_default();
    ids.into_iter().for_each(dispose);
    hooks.into_iter().for_each(unhook);
    unsafe {
        let _ = KillTimer(Some(hwnd(controller)), TIMER_RECONCILE);
        let _ = KillTimer(Some(hwnd(controller)), TIMER_BLUR);
        let _ = DestroyWindow(hwnd(controller));
        PostQuitMessage(0);
    }
}
