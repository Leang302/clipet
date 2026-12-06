//! Screen privacy: password-protected overlays over other apps' windows or
//! over fixed screen regions (Windows). See `docs/SCREEN_PRIVACY.md`.
//!
//! Layout:
//! * `auth` / `credential` — master password (Argon2id, DPAPI-sealed file).
//! * `session` — the protection lifecycle; the only place that decides
//!   whether an overlay may be removed.
//! * `settings` — preferences, and which changes count as weakening.
//! * `geometry`, `blur`, `layout` — pure math shared with the Windows host.
//! * `win` — the Windows host: overlay windows, tracking, selection, capture.
//!
//! This file is the glue: Tauri commands, the one authentication dialog, the
//! event pump that turns host events into manager calls, auto-lock, global
//! shortcuts and the tray badge. The service lock is never held while calling
//! into Tauri windows or the tray (those hop to the main thread).

pub mod auth;
#[cfg_attr(not(windows), allow(dead_code))]
mod blur;
mod credential;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod geometry;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod layout;
pub mod session;
pub mod settings;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod targets;
#[cfg(windows)]
mod win;

use auth::{Authenticator, Purpose, Verifier, VerifyError};
use credential::CredentialStore;
use serde::Serialize;
use session::{AuthRequest, Authorized, Look, Manager, OverlayHost, SelectMode, SessionId, State, Target, WindowIdentity};
use settings::{PrivacySettings, RenderMode, SettingsStore};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager as _};
use zeroize::Zeroizing;

pub const WINDOW_LABEL: &str = "privacy";
const CHANGED_EVENT: &str = "clipet://privacy-changed";

/// What the OS side reports. Sent over a channel, never by calling back into
/// the service, because the service holds its lock while calling the host.
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum HostEvent {
    TargetGone(SessionId),
    UnlockClicked(SessionId),
    RenderFellBack(SessionId, String),
    Foreground(Option<SessionId>),
    /// `None`: the user cancelled. `Err`: the selection couldn't be used.
    SelectionDone(Option<Result<Target, String>>),
    /// A window of a registered application appeared.
    RuleWindow(WindowIdentity, String),
}

#[derive(Clone, Debug, Serialize)]
pub struct WindowChoice {
    pub hwnd: isize,
    pub title: String,
    pub app: String,
}

/// The OS side of screen privacy.
pub trait Platform: OverlayHost {
    fn unsupported_reason(&self) -> Option<String>;
    fn start_selection(&self, mode: SelectMode) -> Result<(), String>;
    /// The selection was handled (protected or failed): remove the selection
    /// surface if it is still up and give focus back.
    fn end_selection(&self);
    fn list_windows(&self) -> Vec<WindowChoice>;
    /// Distinct executables that have eligible windows open.
    fn running_apps(&self) -> Vec<RunningApp>;
    fn resolve_window(&self, hwnd: isize) -> Result<Target, String>;
    /// Watch for windows of these executables (registered applications),
    /// reporting existing ones right away.
    fn watch_executables(&self, exes: Vec<String>);
    fn system_idle_ms(&self) -> u64;
    fn shutdown(&self);
}

struct Delegate(Arc<dyn Platform>);

impl OverlayHost for Delegate {
    fn cover(&self, id: SessionId, target: &Target, look: &Look) -> Result<(), String> {
        self.0.cover(id, target, look)
    }
    fn uncover(&self, id: SessionId) {
        self.0.uncover(id)
    }
    fn dispose(&self, id: SessionId) {
        self.0.dispose(id)
    }
    fn set_look(&self, id: SessionId, look: &Look) {
        self.0.set_look(id, look)
    }
}

#[cfg(not(windows))]
struct Unsupported;

#[cfg(not(windows))]
impl OverlayHost for Unsupported {
    fn cover(&self, _: SessionId, _: &Target, _: &Look) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    fn uncover(&self, _: SessionId) {}
    fn dispose(&self, _: SessionId) {}
    fn set_look(&self, _: SessionId, _: &Look) {}
}

#[cfg(not(windows))]
const UNSUPPORTED: &str = "Screen privacy is available on Windows only.";

#[cfg(not(windows))]
impl Platform for Unsupported {
    fn unsupported_reason(&self) -> Option<String> {
        Some(UNSUPPORTED.into())
    }
    fn start_selection(&self, _: SelectMode) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }
    fn end_selection(&self) {}
    fn list_windows(&self) -> Vec<WindowChoice> {
        vec![]
    }
    fn running_apps(&self) -> Vec<RunningApp> {
        vec![]
    }
    fn resolve_window(&self, _: isize) -> Result<Target, String> {
        Err(UNSUPPORTED.into())
    }
    fn watch_executables(&self, _: Vec<String>) {}
    fn system_idle_ms(&self) -> u64 {
        0
    }
    fn shutdown(&self) {}
}

#[derive(Clone, Debug, Serialize)]
pub struct Notice {
    pub error: bool,
    pub text: String,
}

#[derive(Clone, Serialize)]
pub struct SessionView {
    pub id: SessionId,
    pub kind: &'static str,
    pub label: String,
    pub detail: String,
    pub state: State,
    pub render: RenderMode,
    pub effective_render: RenderMode,
    pub note: Option<String>,
    pub created_at_ms: u64,
    pub from_rule: bool,
}

#[derive(Serialize)]
pub struct Status {
    pub supported: bool,
    pub unsupported_reason: Option<String>,
    pub password_set: bool,
    pub credential_error: Option<String>,
    pub selecting: Option<SelectMode>,
    pub sessions: Vec<SessionView>,
    pub settings: PrivacySettings,
    pub shortcut_errors: BTreeMap<String, String>,
    pub retry_after_secs: Option<u64>,
    pub notice: Option<Notice>,
    pub autostart: Option<bool>,
}

#[derive(Serialize)]
pub struct AuthInfo {
    pub token: u64,
    pub action: &'static str,
    pub target: Option<String>,
    pub retry_after_secs: Option<u64>,
}

/// Things to do once the service lock is released.
#[derive(Debug, PartialEq)]
enum Effect {
    ShowWindow,
    HideWindowIfOnlyForAuth,
    Changed,
    Exit,
}

struct Inner {
    manager: Manager,
    auth: Authenticator,
    verifier: Option<Verifier>,
    credential_error: Option<String>,
    settings: PrivacySettings,
    /// Settings waiting for the password, by nonce.
    pending_settings: Option<(u64, PrivacySettings)>,
    next_nonce: u64,
    shortcut_errors: BTreeMap<String, String>,
    notice: Option<Notice>,
    /// The window was opened only to ask for the password, so it hides again
    /// afterwards instead of staying on the management view.
    window_for_auth_only: bool,
    window_visible: bool,
    /// Windows of registered apps that the user stopped protecting; they
    /// aren't re-protected until they close.
    dismissed: HashSet<WindowIdentity>,
}

pub struct PrivacyService {
    app: AppHandle,
    platform: Arc<dyn Platform>,
    creds: CredentialStore,
    store: SettingsStore,
    inner: Mutex<Inner>,
    tray_listener: Mutex<Option<Box<dyn Fn(usize) + Send + Sync>>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn look_of(s: &PrivacySettings) -> Look {
    Look { render: s.render, blur_strength: s.blur_strength, color: s.color() }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

fn describe(target: &Target) -> (&'static str, String, String) {
    match target {
        Target::Window { identity, title } => {
            let app = file_name(&identity.exe);
            let label = if title.is_empty() { app.clone() } else { title.clone() };
            ("window", label, app)
        }
        Target::Region { rect } => (
            "region",
            format!("Screen region {}", geometry::dimensions_label(rect)),
            format!("at {}, {}", rect.x, rect.y),
        ),
    }
}

pub fn service(app: &AppHandle) -> Arc<PrivacyService> {
    app.state::<Arc<PrivacyService>>().inner().clone()
}

impl PrivacyService {
    pub fn new(app: AppHandle, data_dir: PathBuf) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<HostEvent>();
        #[cfg(windows)]
        let platform: Arc<dyn Platform> = win::WinHost::start(tx);
        #[cfg(not(windows))]
        let platform: Arc<dyn Platform> = {
            drop(tx);
            Arc::new(Unsupported)
        };
        let creds = CredentialStore::new(&data_dir);
        let (verifier, credential_error) = match creds.load() {
            Ok(v) => (v, None),
            Err(e) => (None, Some(e)),
        };
        let store = SettingsStore::new(&data_dir);
        let settings = store.load();
        let svc = Arc::new(PrivacyService {
            app,
            platform: platform.clone(),
            creds,
            store,
            inner: Mutex::new(Inner {
                manager: Manager::new(Box::new(Delegate(platform))),
                auth: Authenticator::default(),
                verifier,
                credential_error,
                settings,
                pending_settings: None,
                next_nonce: 1,
                shortcut_errors: BTreeMap::new(),
                notice: None,
                window_for_auth_only: false,
                window_visible: false,
                dismissed: HashSet::new(),
            }),
            tray_listener: Mutex::new(None),
        });
        let pump = svc.clone();
        std::thread::Builder::new()
            .name("privacy-events".into())
            .spawn(move || pump.event_loop(rx))
            .expect("privacy event thread");
        svc
    }

    pub fn supported(&self) -> bool {
        self.platform.unsupported_reason().is_none()
    }

    /// Registers shortcuts and starts watching registered apps. Call once,
    /// on the main thread, after the global-shortcut plugin is set up.
    pub fn start(self: &Arc<Self>) {
        if !self.supported() {
            return;
        }
        self.register_shortcuts();
        let exes = self.lock().settings.rules.iter().filter(|r| r.enabled).map(|r| r.exe_path.clone()).collect();
        self.platform.watch_executables(exes);
    }

    pub fn set_tray_listener(&self, f: impl Fn(usize) + Send + Sync + 'static) {
        *self.tray_listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Changed => {
                    let _ = self.app.emit(CHANGED_EVENT, ());
                    let count = self.lock().manager.protecting_count();
                    if let Some(f) = self.tray_listener.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        f(count);
                    }
                }
                Effect::ShowWindow => {
                    self.lock().window_visible = true;
                    if let Some(w) = self.app.get_webview_window(WINDOW_LABEL) {
                        let _ = w.unminimize();
                        let _ = w.center();
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                    let _ = self.app.emit(CHANGED_EVENT, ());
                }
                Effect::HideWindowIfOnlyForAuth => {
                    let hide = {
                        let mut i = self.lock();
                        let hide = i.window_for_auth_only;
                        if hide {
                            i.window_for_auth_only = false;
                            i.window_visible = false;
                        }
                        hide
                    };
                    if hide {
                        if let Some(w) = self.app.get_webview_window(WINDOW_LABEL) {
                            let _ = w.hide();
                        }
                    }
                }
                Effect::Exit => {
                    self.platform.shutdown();
                    self.app.exit(0);
                }
            }
        }
    }

    // ── Status ────────────────────────────────────────────────────────────

    pub fn status(&self) -> Status {
        let autostart = {
            use tauri_plugin_autostart::ManagerExt;
            self.app.autolaunch().is_enabled().ok()
        };
        let i = self.lock();
        Status {
            supported: self.supported(),
            unsupported_reason: self.platform.unsupported_reason(),
            password_set: i.verifier.is_some(),
            credential_error: i.credential_error.clone(),
            selecting: i.manager.selecting().cloned(),
            sessions: i
                .manager
                .sessions()
                .map(|s| {
                    let (kind, label, detail) = describe(&s.target);
                    SessionView {
                        id: s.id,
                        kind,
                        label,
                        detail,
                        state: s.state,
                        render: s.render,
                        effective_render: s.effective_render,
                        note: s.note.clone(),
                        created_at_ms: s.created_at_ms,
                        from_rule: s.from_rule,
                    }
                })
                .collect(),
            settings: i.settings.clone(),
            shortcut_errors: i.shortcut_errors.clone(),
            retry_after_secs: i.auth.retry_after(Instant::now()).map(|d| d.as_secs().max(1)),
            notice: i.notice.clone(),
            autostart,
        }
    }

    pub fn auth_info(&self) -> Option<AuthInfo> {
        let i = self.lock();
        let p = i.manager.pending()?;
        let target = match &p.purpose {
            Purpose::Unlock(id) | Purpose::Remove(id) => i.manager.get(*id).map(|s| describe(&s.target).1),
            _ => None,
        };
        Some(AuthInfo {
            token: p.token,
            action: p.purpose.describe(),
            target,
            retry_after_secs: i.auth.retry_after(Instant::now()).map(|d| d.as_secs().max(1)),
        })
    }

    fn notice(&self, error: bool, text: impl Into<String>) {
        self.lock().notice = Some(Notice { error, text: text.into() });
    }

    // ── Password ─────────────────────────────────────────────────────────

    pub fn setup_password(&self, password: Zeroizing<String>, confirm: Zeroizing<String>) -> Result<(), String> {
        {
            let i = self.lock();
            if i.verifier.is_some() || self.creds.exists() {
                return Err("A master password is already set. Use Change Password instead.".into());
            }
        }
        auth::validate_new(&password, &confirm)?;
        let v = auth::derive(&password, auth::Cost::DEFAULT)?;
        self.creds.save(&v)?;
        {
            let mut i = self.lock();
            i.verifier = Some(v);
            i.credential_error = None;
            i.notice = Some(Notice { error: false, text: "Master password set.".into() });
        }
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    pub fn change_password(
        &self,
        current: Zeroizing<String>,
        password: Zeroizing<String>,
        confirm: Zeroizing<String>,
    ) -> Result<(), String> {
        let verifier = {
            let i = self.lock();
            i.auth.precheck(Instant::now()).map_err(|e| e.to_string())?;
            i.verifier.clone().ok_or_else(|| VerifyError::NotConfigured.to_string())?
        };
        let proof = auth::prove(&verifier, &current);
        self.lock()
            .auth
            .conclude(proof, Purpose::ResetSecurity, Instant::now())
            .map_err(|e| match e {
                VerifyError::Wrong { .. } => "The current password is incorrect.".to_string(),
                e => e.to_string(),
            })?;
        auth::validate_new(&password, &confirm)?;
        let v = auth::derive(&password, auth::Cost::DEFAULT)?;
        self.creds.save(&v)?;
        {
            let mut i = self.lock();
            i.verifier = Some(v);
            i.notice = Some(Notice { error: false, text: "Master password changed.".into() });
        }
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    // ── Authentication dialog ────────────────────────────────────────────

    /// Opens (or re-shows) the password dialog for `purpose`.
    fn request(&self, purpose: Purpose) -> Result<(), String> {
        let effects = {
            let mut i = self.lock();
            if i.verifier.is_none() {
                return Err(i
                    .credential_error
                    .clone()
                    .map(|e| format!("Can't check the password: {e}"))
                    .unwrap_or_else(|| "No master password is set.".into()));
            }
            let opened = i.manager.request_auth(purpose)?;
            if matches!(opened, AuthRequest::Opened(_)) && !i.window_visible {
                i.window_for_auth_only = true;
            }
            vec![Effect::ShowWindow, Effect::Changed]
        };
        self.run(effects);
        Ok(())
    }

    pub fn auth_submit(&self, token: u64, password: Zeroizing<String>) -> Result<(), String> {
        let verifier = {
            let mut i = self.lock();
            i.auth.precheck(Instant::now()).map_err(|e| e.to_string())?;
            i.manager.begin_attempt(token)?;
            match i.verifier.clone() {
                Some(v) => v,
                None => {
                    i.manager.attempt_failed(token);
                    return Err(VerifyError::NotConfigured.to_string());
                }
            }
        };
        // The slow part, without the lock. Overlays stay up throughout.
        let proof = auth::prove(&verifier, &password);
        drop(password);
        let (result, effects) = {
            let mut i = self.lock();
            let purpose = match i.manager.pending() {
                Some(p) if p.token == token => p.purpose.clone(),
                _ => return Err("This request is no longer active.".into()),
            };
            match i.auth.conclude(proof, purpose, Instant::now()) {
                Err(e) => {
                    i.manager.attempt_failed(token);
                    (Err(e.to_string()), vec![Effect::Changed])
                }
                Ok(grant) => match i.manager.complete_auth(token, grant, now_ms()) {
                    Err(e) => (Err(e), vec![Effect::Changed]),
                    Ok(done) => {
                        let mut fx = vec![Effect::HideWindowIfOnlyForAuth, Effect::Changed];
                        match done {
                            Authorized::Unlocked(_) => {}
                            Authorized::Removed(_) => {}
                            Authorized::ApplySettings(nonce) => match i.pending_settings.take() {
                                Some((n, s)) if n == nonce => {
                                    drop(i);
                                    let r = self.apply_settings(s);
                                    let mut i = self.lock();
                                    i.notice = Some(match &r {
                                        Ok(()) => Notice { error: false, text: "Settings saved.".into() },
                                        Err(e) => Notice { error: true, text: e.clone() },
                                    });
                                    drop(i);
                                    self.run(fx);
                                    return r;
                                }
                                _ => {}
                            },
                            Authorized::ResetSecurity => {
                                i.verifier = None;
                                i.settings.rules.clear();
                                i.settings.auto_lock.after_secs = None;
                                let s = i.settings.clone();
                                drop(i);
                                let removed = self.creds.delete();
                                let saved = self.store.save(&s);
                                self.platform.watch_executables(vec![]);
                                self.notice(
                                    removed.is_err() || saved.is_err(),
                                    match (removed, saved) {
                                        (Ok(()), Ok(())) => "Screen privacy was reset. Set a new password to use it again.".to_string(),
                                        (Err(e), _) | (_, Err(e)) => format!("Reset didn't finish: {e}"),
                                    },
                                );
                                self.run(fx);
                                return Ok(());
                            }
                            Authorized::Quit => fx = vec![Effect::Exit],
                        }
                        (Ok(()), fx)
                    }
                },
            }
        };
        self.run(effects);
        result
    }

    pub fn auth_cancel(&self, token: u64) {
        let cancelled = self.lock().manager.cancel_auth(token);
        if cancelled {
            self.lock().pending_settings = None;
            self.run(vec![Effect::HideWindowIfOnlyForAuth, Effect::Changed]);
        }
    }

    // ── Protection ───────────────────────────────────────────────────────

    pub fn start_selection(&self, mode: SelectMode) -> Result<(), String> {
        if let Some(r) = self.platform.unsupported_reason() {
            return Err(r);
        }
        {
            let mut i = self.lock();
            let has_password = i.verifier.is_some();
            if let Err(e) = i.manager.begin_selection(mode.clone(), has_password) {
                drop(i);
                if !has_password {
                    self.notice(true, e.clone());
                    self.run(vec![Effect::ShowWindow, Effect::Changed]);
                }
                return Err(e);
            }
            i.notice = None;
        }
        // Out of the way while the user picks something on screen.
        if let Some(w) = self.app.get_webview_window(WINDOW_LABEL) {
            let _ = w.hide();
        }
        self.lock().window_visible = false;
        if let Err(e) = self.platform.start_selection(mode) {
            self.lock().manager.end_selection();
            self.notice(true, e.clone());
            self.run(vec![Effect::ShowWindow, Effect::Changed]);
            return Err(e);
        }
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    fn protect(&self, target: Target, from_rule: bool) -> Result<SessionId, String> {
        let result = {
            let mut i = self.lock();
            if i.verifier.is_none() {
                Err("Set a master password before protecting content.".to_string())
            } else {
                let look = look_of(&i.settings);
                i.manager.protect(target, &look, now_ms(), from_rule)
            }
        };
        self.run(vec![Effect::Changed]);
        result
    }

    pub fn protect_window(&self, hwnd: isize) -> Result<SessionId, String> {
        let target = self.platform.resolve_window(hwnd)?;
        self.protect(target, false)
    }

    pub fn lock_session(&self, id: SessionId) -> Result<(), String> {
        let r = {
            let mut i = self.lock();
            let look = look_of(&i.settings);
            i.manager.lock(id, &look)
        };
        self.run(vec![Effect::Changed]);
        r
    }

    pub fn lock_all(&self) -> Result<(), String> {
        let errors = {
            let mut i = self.lock();
            let look = look_of(&i.settings);
            i.manager.lock_all(&look)
        };
        self.run(vec![Effect::Changed]);
        if errors.is_empty() { Ok(()) } else { Err(errors.join("\n")) }
    }

    pub fn unlock(&self, id: Option<SessionId>) -> Result<(), String> {
        self.request(id.map(Purpose::Unlock).unwrap_or(Purpose::UnlockAll))
    }

    pub fn remove(&self, id: SessionId) -> Result<(), String> {
        let needs_auth = {
            let mut i = self.lock();
            let identity = match i.manager.get(id).map(|s| (s.from_rule, s.target.clone())) {
                Some((true, Target::Window { identity, .. })) => Some(identity),
                _ => None,
            };
            match i.manager.remove_unprotected(id) {
                Ok(()) => {
                    if let Some(identity) = identity {
                        i.dismissed.insert(identity);
                    }
                    false
                }
                Err(_) if i.manager.get(id).is_some_and(|s| s.is_protecting()) => {
                    if let Some(identity) = identity {
                        // Takes effect only if the password is then entered.
                        i.dismissed.insert(identity);
                    }
                    true
                }
                Err(e) => return Err(e),
            }
        };
        if needs_auth {
            return self.request(Purpose::Remove(id));
        }
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    /// "Unlock" from a shortcut or the tray: one locked area → ask for it;
    /// several → the management view, where each has its own Unlock button.
    pub fn unlock_interface(&self) {
        let locked: Vec<_> = self.lock().manager.sessions().filter(|s| s.state == State::Locked).map(|s| s.id).collect();
        match locked.as_slice() {
            [id] => {
                let _ = self.unlock(Some(*id));
            }
            _ => self.open_window(),
        }
    }

    pub fn open_window(&self) {
        self.lock().window_for_auth_only = false;
        self.run(vec![Effect::ShowWindow]);
    }

    pub fn window_closed(&self) {
        let mut i = self.lock();
        i.window_visible = false;
        i.window_for_auth_only = false;
        i.notice = None;
    }

    /// Alt+F4 on the privacy window: hide it, and if it was asking for the
    /// password, that request is cancelled (everything stays locked).
    pub fn close_requested(&self) {
        if let Some(w) = self.app.get_webview_window(WINDOW_LABEL) {
            let _ = w.hide();
        }
        let token = self.lock().manager.pending().map(|p| p.token);
        if let Some(t) = token {
            self.auth_cancel(t);
        }
        self.window_closed();
        self.run(vec![Effect::Changed]);
    }

    /// Tray → "Privacy Settings…" / "Manage Protected Areas…".
    pub fn open_tab(&self, tab: &'static str) {
        self.open_window();
        let _ = self.app.emit("clipet://privacy-tab", tab);
    }

    /// Tray → Quit. Needs the password while anything is protected.
    pub fn request_quit(&self) {
        if self.lock().manager.protecting_count() == 0 {
            self.run(vec![Effect::Exit]);
        } else if let Err(e) = self.request(Purpose::Quit) {
            self.notice(true, e);
            self.open_window();
        }
    }

    pub fn request_reset(&self) -> Result<(), String> {
        self.request(Purpose::ResetSecurity)
    }

    // ── Settings ─────────────────────────────────────────────────────────

    /// Ok(true): saved. Ok(false): it weakens protection, so the password
    /// dialog was opened and the settings apply once it succeeds.
    pub fn save_settings(&self, new: PrivacySettings) -> Result<bool, String> {
        new.validate()?;
        for (_, s) in new.shortcuts.entries() {
            if let Some(s) = s {
                s.parse::<tauri_plugin_global_shortcut::Shortcut>()
                    .map_err(|_| format!("“{s}” isn't a shortcut Clipet understands. Try something like Ctrl+Alt+B."))?;
            }
        }
        let needs_auth = {
            let mut i = self.lock();
            if i.verifier.is_some() && i.settings.weakened_by(&new) {
                let nonce = i.next_nonce;
                i.next_nonce += 1;
                i.pending_settings = Some((nonce, new.clone()));
                Some(nonce)
            } else {
                None
            }
        };
        match needs_auth {
            Some(nonce) => {
                if let Err(e) = self.request(Purpose::ApplySettings(nonce)) {
                    self.lock().pending_settings = None;
                    return Err(e);
                }
                Ok(false)
            }
            None => self.apply_settings(new).map(|()| true),
        }
    }

    fn apply_settings(&self, new: PrivacySettings) -> Result<(), String> {
        self.store.save(&new)?;
        let (shortcuts_changed, exes) = {
            let mut i = self.lock();
            let shortcuts_changed = i.settings.shortcuts != new.shortcuts;
            let restyle = i.settings.render != new.render
                || i.settings.blur_strength != new.blur_strength
                || i.settings.blackout_color != new.blackout_color;
            i.settings = new;
            if restyle {
                let look = look_of(&i.settings);
                i.manager.restyle(&look);
            }
            (shortcuts_changed, i.settings.rules.iter().filter(|r| r.enabled).map(|r| r.exe_path.clone()).collect())
        };
        if self.supported() {
            if shortcuts_changed {
                self.register_shortcuts();
            }
            self.platform.watch_executables(exes);
        }
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    pub fn set_autostart(&self, enabled: bool) -> Result<(), String> {
        use tauri_plugin_autostart::ManagerExt;
        let l = self.app.autolaunch();
        let r = if enabled { l.enable() } else { l.disable() };
        r.map_err(|e| format!("Couldn't change the startup setting: {e}"))?;
        self.run(vec![Effect::Changed]);
        Ok(())
    }

    // ── Global shortcuts ─────────────────────────────────────────────────

    /// (Re-)registers the four privacy shortcuts on the main thread (the
    /// hotkey window lives there) and records any that Windows refused.
    fn register_shortcuts(&self) {
        let svc = service(&self.app);
        let work = move || {
            use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
            let gs = svc.app.global_shortcut();
            let previous: Vec<Shortcut> = REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
            for s in previous {
                let _ = gs.unregister(s);
            }
            let shortcuts = svc.lock().settings.shortcuts.clone();
            let history = history_shortcut();
            let mut errors = BTreeMap::new();
            for (action, accel) in shortcuts.entries() {
                let Some(accel) = accel else { continue };
                let Ok(sc) = accel.parse::<Shortcut>() else {
                    errors.insert(action.to_string(), format!("“{accel}” isn't a valid shortcut."));
                    continue;
                };
                if sc == history {
                    errors.insert(action.to_string(), format!("{accel} already opens Clipboard History."));
                    continue;
                }
                let target = svc.clone();
                let act = action;
                let registered = gs.on_shortcut(sc, move |_app, _s, event| {
                    if event.state() == ShortcutState::Pressed {
                        target.shortcut_pressed(act);
                    }
                });
                match registered {
                    Ok(()) => REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).push(sc),
                    Err(e) => {
                        errors.insert(
                            action.to_string(),
                            format!("{accel} couldn't be registered (another app may be using it): {e}"),
                        );
                    }
                }
            }
            svc.lock().shortcut_errors = errors;
            svc.run(vec![Effect::Changed]);
        };
        let _ = self.app.run_on_main_thread(work);
    }

    fn shortcut_pressed(self: &Arc<Self>, action: &'static str) {
        // Off the hotkey callback: selection and dialogs do real work.
        let svc = self.clone();
        std::thread::spawn(move || match action {
            "protect_window" => {
                let _ = svc.start_selection(SelectMode::Window);
            }
            "protect_region" => {
                let _ = svc.start_selection(SelectMode::Region);
            }
            "lock_all" => {
                if let Err(e) = svc.lock_all() {
                    svc.notice(true, e);
                    svc.open_window();
                }
            }
            "unlock" => svc.unlock_interface(),
            _ => {}
        });
    }

    // ── Host events and auto-lock ────────────────────────────────────────

    fn event_loop(self: Arc<Self>, rx: Receiver<HostEvent>) {
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(ev) => self.handle(ev),
                Err(RecvTimeoutError::Timeout) => self.tick(),
                Err(RecvTimeoutError::Disconnected) => {
                    // No host (non-Windows): auto-lock has nothing to do.
                    if !self.supported() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    self.tick();
                }
            }
        }
    }

    fn tick(&self) {
        let idle = self.platform.system_idle_ms();
        let locked = {
            let mut i = self.lock();
            if i.settings.auto_lock.after_secs.is_none() {
                return;
            }
            let cfg = i.settings.auto_lock.clone();
            let look = look_of(&i.settings);
            i.manager.auto_lock(&cfg, now_ms(), idle, &look)
        };
        if !locked.is_empty() {
            self.run(vec![Effect::Changed]);
        }
    }

    fn handle(&self, ev: HostEvent) {
        let effects = match ev {
            HostEvent::TargetGone(id) => {
                let mut i = self.lock();
                if let Some(Target::Window { identity, .. }) = i.manager.get(id).map(|s| s.target.clone()) {
                    i.dismissed.remove(&identity);
                }
                if i.manager.target_gone(id) {
                    vec![Effect::HideWindowIfOnlyForAuth, Effect::Changed]
                } else {
                    vec![Effect::Changed]
                }
            }
            HostEvent::UnlockClicked(id) => {
                if let Err(e) = self.request(Purpose::Unlock(id)) {
                    self.notice(true, e);
                    self.open_window();
                }
                vec![]
            }
            HostEvent::RenderFellBack(id, reason) => {
                self.lock().manager.render_fell_back(id, reason);
                vec![Effect::Changed]
            }
            HostEvent::Foreground(id) => {
                self.lock().manager.foreground_changed(id, now_ms());
                vec![]
            }
            HostEvent::SelectionDone(result) => {
                self.lock().manager.end_selection();
                let fx = match result {
                    None => vec![Effect::Changed],
                    Some(Ok(target)) => {
                        if let Err(e) = self.protect(target, false) {
                            self.notice(true, format!("Couldn't protect that: {e}"));
                            vec![Effect::ShowWindow, Effect::Changed]
                        } else {
                            vec![Effect::Changed]
                        }
                    }
                    Some(Err(e)) => {
                        self.notice(true, e);
                        vec![Effect::ShowWindow, Effect::Changed]
                    }
                };
                self.platform.end_selection();
                fx
            }
            HostEvent::RuleWindow(identity, title) => {
                let skip = {
                    let i = self.lock();
                    i.verifier.is_none() || i.dismissed.contains(&identity) || i.settings.rule_for(&identity.exe).is_none()
                };
                if !skip {
                    let target = Target::Window { identity, title };
                    let exists = self.lock().manager.find(&target).is_some();
                    if !exists {
                        if let Err(e) = self.protect(target, true) {
                            self.notice(true, format!("A registered app couldn't be protected: {e}"));
                        }
                    }
                }
                vec![Effect::Changed]
            }
        };
        self.run(effects);
    }

}

/// The tray icon with a lavender dot in the corner: shown while anything is
/// protected.
pub fn badge_icon(base: &tauri::image::Image<'_>) -> tauri::image::Image<'static> {
    let (w, h) = (base.width() as i64, base.height() as i64);
    let mut rgba = base.rgba().to_vec();
    let r = (w.min(h) as f64 * 0.24).max(2.0);
    let (cx, cy) = (w as f64 - r - 0.5, h as f64 - r - 0.5);
    for y in 0..h {
        for x in 0..w {
            let d = ((x as f64 - cx).powi(2) + (y as f64 - cy).powi(2)).sqrt();
            let px = ((y * w + x) * 4) as usize;
            let color: Option<[u8; 4]> = if d <= r - 1.5 {
                Some([0x8b, 0x7c, 0xff, 0xff])
            } else if d <= r {
                Some([0xff, 0xff, 0xff, 0xff])
            } else {
                None
            };
            if let Some(c) = color {
                rgba[px..px + 4].copy_from_slice(&c);
            }
        }
    }
    tauri::image::Image::new_owned(rgba, w as u32, h as u32)
}

static REGISTERED: Mutex<Vec<tauri_plugin_global_shortcut::Shortcut>> = Mutex::new(Vec::new());

fn history_shortcut() -> tauri_plugin_global_shortcut::Shortcut {
    use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};
    #[cfg(target_os = "macos")]
    let primary = Modifiers::SUPER;
    #[cfg(not(target_os = "macos"))]
    let primary = Modifiers::CONTROL;
    Shortcut::new(Some(Modifiers::SHIFT | primary), Code::KeyV)
}

// ── Tauri commands ──────────────────────────────────────────────────────────
//
// All async + spawn_blocking: password hashing takes a few hundred ms and the
// host waits for its overlay thread, neither of which may block the main
// thread (sync commands run there).

async fn blocking<T: Send + 'static>(app: AppHandle, f: impl FnOnce(Arc<PrivacyService>) -> T + Send + 'static) -> Result<T, String> {
    let svc = service(&app);
    tauri::async_runtime::spawn_blocking(move || f(svc)).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn privacy_status(app: AppHandle) -> Result<Status, String> {
    blocking(app, |s| s.status()).await
}

#[tauri::command]
pub async fn privacy_setup_password(app: AppHandle, password: String, confirm: String) -> Result<(), String> {
    let (p, c) = (Zeroizing::new(password), Zeroizing::new(confirm));
    blocking(app, move |s| s.setup_password(p, c)).await?
}

#[tauri::command]
pub async fn privacy_change_password(app: AppHandle, current: String, password: String, confirm: String) -> Result<(), String> {
    let (cur, p, c) = (Zeroizing::new(current), Zeroizing::new(password), Zeroizing::new(confirm));
    blocking(app, move |s| s.change_password(cur, p, c)).await?
}

#[tauri::command]
pub async fn privacy_start_selection(app: AppHandle, mode: String) -> Result<(), String> {
    let mode = match mode.as_str() {
        "window" => SelectMode::Window,
        "region" => SelectMode::Region,
        _ => return Err("Unknown protection mode.".into()),
    };
    blocking(app, move |s| s.start_selection(mode)).await?
}

#[tauri::command]
pub async fn privacy_list_windows(app: AppHandle) -> Result<Vec<WindowChoice>, String> {
    blocking(app, |s| s.platform.list_windows()).await
}

#[tauri::command]
pub async fn privacy_protect_window(app: AppHandle, hwnd: isize) -> Result<SessionId, String> {
    blocking(app, move |s| s.protect_window(hwnd)).await?
}

#[tauri::command]
pub async fn privacy_lock(app: AppHandle, id: Option<SessionId>) -> Result<(), String> {
    blocking(app, move |s| match id {
        Some(id) => s.lock_session(id),
        None => s.lock_all(),
    })
    .await?
}

#[tauri::command]
pub async fn privacy_unlock(app: AppHandle, id: Option<SessionId>) -> Result<(), String> {
    blocking(app, move |s| s.unlock(id)).await?
}

#[tauri::command]
pub async fn privacy_remove(app: AppHandle, id: SessionId) -> Result<(), String> {
    blocking(app, move |s| s.remove(id)).await?
}

#[tauri::command]
pub async fn privacy_auth_get(app: AppHandle) -> Result<Option<AuthInfo>, String> {
    blocking(app, |s| s.auth_info()).await
}

#[tauri::command]
pub async fn privacy_auth_submit(app: AppHandle, token: u64, password: String) -> Result<(), String> {
    let p = Zeroizing::new(password);
    blocking(app, move |s| s.auth_submit(token, p)).await?
}

#[tauri::command]
pub async fn privacy_auth_cancel(app: AppHandle, token: u64) -> Result<(), String> {
    blocking(app, move |s| s.auth_cancel(token)).await
}

#[tauri::command]
pub async fn privacy_save_settings(app: AppHandle, settings: PrivacySettings) -> Result<bool, String> {
    blocking(app, move |s| s.save_settings(settings)).await?
}

#[tauri::command]
pub async fn privacy_reset(app: AppHandle) -> Result<(), String> {
    blocking(app, |s| s.request_reset()).await?
}

#[tauri::command]
pub async fn privacy_set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    blocking(app, move |s| s.set_autostart(enabled)).await?
}

#[tauri::command]
pub async fn privacy_close_window(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(WINDOW_LABEL) {
        let _ = w.hide();
    }
    blocking(app, |s| s.window_closed()).await
}

/// Apps with open windows right now, for registering an application by its
/// real executable path (no file dialog plugin needed).
#[tauri::command]
pub async fn privacy_running_apps(app: AppHandle) -> Result<Vec<RunningApp>, String> {
    blocking(app, |s| s.platform.running_apps()).await
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct RunningApp {
    pub exe_path: String,
    pub name: String,
}
