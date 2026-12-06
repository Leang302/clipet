//! Protection sessions and their lifecycle (the "ProtectionManager").
//!
//! Every protected window or region is one `Session`. All state changes go
//! through `Manager`, which is the single place that decides whether an action
//! is allowed: removing an overlay from a locked session is only reachable via
//! `complete_auth`, which needs an `AuthGrant` for exactly that purpose.
//!
//! ```text
//!            protect/lock                 request_auth            grant
//! Unprotected ───────────► Locking ──► Locked ─────────► Authenticating ──► Unlocking ──► Unprotected
//!      ▲                      │          ▲  ▲ cancel / wrong password │
//!      │                      │ fail     │  └─────────────────────────┘
//!      │                      ▼          │
//!      └────── remove ──── Error ────────┘ (retry lock)
//! target closed / removed with grant ──► Disposed (dropped from the map)
//! ```
//!
//! The OS side (`OverlayHost`) is called while the manager is locked, so a
//! host must never call back into the manager synchronously; the Windows host
//! reports its events through a channel instead.

use super::auth::{AuthGrant, Purpose};
use super::geometry::Rect;
use super::settings::{AutoLock, AutoLockBasis, RenderMode};
use serde::Serialize;
use std::collections::BTreeMap;

pub type SessionId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Locking,
    Locked,
    Authenticating,
    Unlocking,
    Unprotected,
    Error,
    Disposed,
}

/// A window is identified by its handle *and* the process that owns it, down
/// to that process's start time: Windows reuses handles and process ids, and
/// a recycled handle must never inherit someone else's protection.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct WindowIdentity {
    pub hwnd: isize,
    pub pid: u32,
    /// Process creation time (FILETIME, 100 ns ticks).
    pub process_started: u64,
    /// Full executable path, as Windows reports it.
    pub exe: String,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Window { identity: WindowIdentity, title: String },
    Region { rect: Rect },
}

impl Target {
    fn same_as(&self, other: &Target) -> bool {
        match (self, other) {
            (Target::Window { identity: a, .. }, Target::Window { identity: b, .. }) => a == b,
            (Target::Region { rect: a }, Target::Region { rect: b }) => a == b,
            _ => false,
        }
    }
}

/// How an overlay looks. Blackout needs no capture at all.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub render: RenderMode,
    pub blur_strength: u8,
    pub color: (u8, u8, u8),
}

/// The OS side. `cover` must leave an opaque overlay in place (or report the
/// target hidden) before returning `Ok`; it must never show raw content.
pub trait OverlayHost: Send + Sync {
    fn cover(&self, id: SessionId, target: &Target, look: &Look) -> Result<(), String>;
    /// Removes the overlay (and any capture) but keeps watching the target,
    /// so it can be locked again and its closure is noticed.
    fn uncover(&self, id: SessionId);
    /// Forgets the session entirely and releases everything it held.
    fn dispose(&self, id: SessionId);
    fn set_look(&self, id: SessionId, look: &Look);
}

#[derive(Clone, Debug, Serialize)]
pub struct Session {
    pub id: SessionId,
    pub target: Target,
    pub state: State,
    /// What the user asked for.
    pub render: RenderMode,
    /// What is actually showing (blur falls back to blackout).
    pub effective_render: RenderMode,
    pub note: Option<String>,
    pub created_at_ms: u64,
    #[serde(skip)]
    unlocked_at_ms: Option<u64>,
    /// When the target last stopped being the foreground window (app-basis
    /// auto-lock). `None` while it is in the foreground.
    #[serde(skip)]
    inactive_since_ms: Option<u64>,
    #[serde(skip)]
    foreground: bool,
    /// Created by a registered-application rule.
    pub from_rule: bool,
}

impl Session {
    pub fn is_protecting(&self) -> bool {
        matches!(self.state, State::Locking | State::Locked | State::Authenticating | State::Unlocking)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectMode {
    Window,
    Region,
}

#[derive(Clone, Debug)]
pub struct PendingAuth {
    pub token: u64,
    pub purpose: Purpose,
}

#[derive(Debug, PartialEq)]
pub enum AuthRequest {
    /// A new dialog should open for this token.
    Opened(u64),
    /// A dialog is already open (for this or another purpose); show it again.
    AlreadyOpen(u64),
}

/// What a completed authentication did. The service acts on the last three.
#[derive(Debug, PartialEq)]
pub enum Authorized {
    Unlocked(Vec<SessionId>),
    Removed(SessionId),
    ApplySettings(u64),
    ResetSecurity,
    Quit,
}

pub struct Manager {
    host: Box<dyn OverlayHost>,
    sessions: BTreeMap<SessionId, Session>,
    next_id: SessionId,
    selecting: Option<SelectMode>,
    pending: Option<PendingAuth>,
    next_token: u64,
}

impl Manager {
    pub fn new(host: Box<dyn OverlayHost>) -> Self {
        Manager { host, sessions: BTreeMap::new(), next_id: 1, selecting: None, pending: None, next_token: 1 }
    }

    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.values()
    }

    pub fn get(&self, id: SessionId) -> Option<&Session> {
        self.sessions.get(&id)
    }

    pub fn selecting(&self) -> Option<&SelectMode> {
        self.selecting.as_ref()
    }

    pub fn pending(&self) -> Option<&PendingAuth> {
        self.pending.as_ref()
    }

    /// Sessions currently hiding content.
    pub fn protecting_count(&self) -> usize {
        self.sessions.values().filter(|s| s.is_protecting()).count()
    }

    pub fn find(&self, target: &Target) -> Option<SessionId> {
        self.sessions.values().find(|s| s.target.same_as(target)).map(|s| s.id)
    }

    pub fn begin_selection(&mut self, mode: SelectMode, password_set: bool) -> Result<(), String> {
        if !password_set {
            return Err("Set a master password before protecting content.".into());
        }
        if self.selecting.is_some() {
            return Err("A selection is already in progress.".into());
        }
        self.selecting = Some(mode);
        Ok(())
    }

    pub fn end_selection(&mut self) {
        self.selecting = None;
    }

    /// Protects `target`. Asking again for something already protected never
    /// makes a second overlay: a locked one is left alone, an unlocked one is
    /// locked again.
    pub fn protect(&mut self, target: Target, look: &Look, now_ms: u64, from_rule: bool) -> Result<SessionId, String> {
        self.selecting = None;
        if let Some(id) = self.find(&target) {
            self.lock(id, look)?;
            return Ok(id);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.sessions.insert(
            id,
            Session {
                id,
                target,
                state: State::Locking,
                render: look.render,
                effective_render: look.render,
                note: None,
                created_at_ms: now_ms,
                unlocked_at_ms: None,
                inactive_since_ms: None,
                foreground: false,
                from_rule,
            },
        );
        let target = self.sessions[&id].target.clone();
        match self.host.cover(id, &target, look) {
            Ok(()) => {
                self.sessions.get_mut(&id).unwrap().state = State::Locked;
                Ok(id)
            }
            Err(e) => {
                // Nothing is protected: don't keep a session that claims it is.
                self.host.dispose(id);
                self.sessions.remove(&id);
                Err(e)
            }
        }
    }

    /// Locks an unlocked (or failed) session again. No password needed.
    pub fn lock(&mut self, id: SessionId, look: &Look) -> Result<(), String> {
        let s = self.sessions.get_mut(&id).ok_or("That protected area no longer exists.")?;
        match s.state {
            State::Locking | State::Locked | State::Authenticating | State::Unlocking => return Ok(()),
            State::Disposed => return Err("That protected area no longer exists.".into()),
            State::Unprotected | State::Error => {}
        }
        s.state = State::Locking;
        s.render = look.render;
        s.effective_render = look.render;
        s.note = None;
        let target = s.target.clone();
        let result = self.host.cover(id, &target, look);
        let s = self.sessions.get_mut(&id).unwrap();
        match result {
            Ok(()) => {
                s.state = State::Locked;
                s.unlocked_at_ms = None;
                Ok(())
            }
            Err(e) => {
                s.state = State::Error;
                s.note = Some(e.clone());
                Err(e)
            }
        }
    }

    /// Locks everything that is unlocked. Returns the errors, if any.
    pub fn lock_all(&mut self, look: &Look) -> Vec<String> {
        let ids: Vec<_> = self
            .sessions
            .values()
            .filter(|s| matches!(s.state, State::Unprotected | State::Error))
            .map(|s| s.id)
            .collect();
        ids.into_iter().filter_map(|id| self.lock(id, look).err()).collect()
    }

    /// Starts authentication for `purpose`. Only one dialog exists at a time:
    /// a second request while one is open just brings that one back.
    pub fn request_auth(&mut self, purpose: Purpose) -> Result<AuthRequest, String> {
        if let Some(p) = &self.pending {
            return Ok(AuthRequest::AlreadyOpen(p.token));
        }
        match &purpose {
            Purpose::Unlock(id) => {
                let s = self.sessions.get(id).ok_or("That protected area no longer exists.")?;
                if s.state != State::Locked {
                    return Err("That area isn't locked.".into());
                }
            }
            Purpose::UnlockAll => {
                if !self.sessions.values().any(|s| s.state == State::Locked) {
                    return Err("Nothing is locked.".into());
                }
            }
            Purpose::Remove(id) => {
                if !self.sessions.contains_key(id) {
                    return Err("That protected area no longer exists.".into());
                }
            }
            Purpose::ApplySettings(_) | Purpose::ResetSecurity | Purpose::Quit => {}
        }
        let token = self.next_token;
        self.next_token += 1;
        self.set_authenticating(&purpose, true);
        self.pending = Some(PendingAuth { token, purpose });
        Ok(AuthRequest::Opened(token))
    }

    fn affected(&self, purpose: &Purpose) -> Vec<SessionId> {
        match purpose {
            Purpose::Unlock(id) => vec![*id],
            Purpose::UnlockAll => self.sessions.keys().copied().collect(),
            _ => vec![],
        }
    }

    fn set_authenticating(&mut self, purpose: &Purpose, on: bool) {
        let (from, to) = if on {
            (State::Locked, State::Authenticating)
        } else {
            (State::Authenticating, State::Locked)
        };
        for id in self.affected(purpose) {
            if let Some(s) = self.sessions.get_mut(&id).filter(|s| s.state == from) {
                s.state = to;
            }
        }
    }

    fn pending_for(&self, token: u64) -> Result<&PendingAuth, String> {
        self.pending
            .as_ref()
            .filter(|p| p.token == token)
            .ok_or_else(|| "This request is no longer active.".to_string())
    }

    /// A password check is about to run for `token`.
    pub fn begin_attempt(&mut self, token: u64) -> Result<Purpose, String> {
        let purpose = self.pending_for(token)?.purpose.clone();
        self.set_authenticating(&purpose, true);
        Ok(purpose)
    }

    /// The password was wrong (or verification failed): everything stays
    /// locked and the dialog stays open for another try.
    pub fn attempt_failed(&mut self, token: u64) {
        if let Ok(p) = self.pending_for(token).map(|p| p.purpose.clone()) {
            self.set_authenticating(&p, false);
        }
    }

    /// Escape / Cancel: nothing changes except that the dialog goes away.
    pub fn cancel_auth(&mut self, token: u64) -> bool {
        let Ok(p) = self.pending_for(token).map(|p| p.purpose.clone()) else { return false };
        self.set_authenticating(&p, false);
        self.pending = None;
        true
    }

    /// The only path that removes protection from a locked session.
    pub fn complete_auth(&mut self, token: u64, grant: AuthGrant, now_ms: u64) -> Result<Authorized, String> {
        let pending = self.pending_for(token)?.clone();
        if grant.purpose() != &pending.purpose {
            self.set_authenticating(&pending.purpose, false);
            return Err("Authentication was for a different action.".into());
        }
        self.pending = None;
        Ok(match pending.purpose {
            Purpose::Unlock(_) | Purpose::UnlockAll => {
                let mut done = vec![];
                for id in self.affected(&pending.purpose) {
                    let Some(s) = self.sessions.get_mut(&id) else { continue };
                    if !matches!(s.state, State::Locked | State::Authenticating) {
                        continue;
                    }
                    s.state = State::Unlocking;
                    self.host.uncover(id);
                    let s = self.sessions.get_mut(&id).unwrap();
                    s.state = State::Unprotected;
                    s.unlocked_at_ms = Some(now_ms);
                    s.inactive_since_ms = if s.foreground { None } else { Some(now_ms) };
                    done.push(id);
                }
                Authorized::Unlocked(done)
            }
            Purpose::Remove(id) => {
                self.dispose(id);
                Authorized::Removed(id)
            }
            Purpose::ApplySettings(n) => Authorized::ApplySettings(n),
            Purpose::ResetSecurity => {
                self.dispose_all();
                Authorized::ResetSecurity
            }
            Purpose::Quit => {
                self.dispose_all();
                Authorized::Quit
            }
        })
    }

    /// Stops tracking a session that isn't hiding anything. Locked ones need
    /// `Purpose::Remove` through `complete_auth`.
    pub fn remove_unprotected(&mut self, id: SessionId) -> Result<(), String> {
        let s = self.sessions.get(&id).ok_or("That protected area no longer exists.")?;
        if s.is_protecting() {
            return Err("Enter your password to stop protecting a locked area.".into());
        }
        self.dispose(id);
        Ok(())
    }

    fn dispose(&mut self, id: SessionId) {
        if let Some(mut s) = self.sessions.remove(&id) {
            s.state = State::Disposed;
            self.host.dispose(id);
        }
    }

    fn dispose_all(&mut self) {
        let ids: Vec<_> = self.sessions.keys().copied().collect();
        ids.into_iter().for_each(|id| self.dispose(id));
    }

    /// The target window closed (or its handle now belongs to someone else).
    /// Returns true if an open auth dialog was about this session and closed.
    pub fn target_gone(&mut self, id: SessionId) -> bool {
        self.dispose(id);
        let stale = matches!(&self.pending, Some(PendingAuth { purpose: Purpose::Unlock(p) | Purpose::Remove(p), .. }) if *p == id);
        if stale {
            self.pending = None;
        }
        // An "unlock all" with nothing left to unlock is over too.
        if matches!(&self.pending, Some(PendingAuth { purpose: Purpose::UnlockAll, .. }))
            && !self.sessions.values().any(|s| s.is_protecting())
        {
            self.pending = None;
            return true;
        }
        stale
    }

    /// Blur couldn't start or stopped working; the host already shows blackout.
    pub fn render_fell_back(&mut self, id: SessionId, reason: String) {
        if let Some(s) = self.sessions.get_mut(&id) {
            s.effective_render = RenderMode::Blackout;
            s.note = Some(reason);
        }
    }

    /// Applies new look settings to every overlay.
    pub fn restyle(&mut self, look: &Look) {
        for s in self.sessions.values_mut() {
            s.render = look.render;
            s.effective_render = look.render;
            s.note = None;
            if s.is_protecting() {
                self.host.set_look(s.id, look);
            }
        }
    }

    /// Which session's window (if any) is now the foreground window.
    pub fn foreground_changed(&mut self, active: Option<SessionId>, now_ms: u64) {
        for s in self.sessions.values_mut() {
            let is_fg = Some(s.id) == active;
            if s.foreground && !is_fg {
                s.inactive_since_ms = Some(now_ms);
            }
            if is_fg {
                s.inactive_since_ms = None;
            }
            s.foreground = is_fg;
        }
    }

    /// Locks unlocked sessions that have been inactive long enough. Returns
    /// the ids locked (and errors are recorded on the sessions).
    pub fn auto_lock(&mut self, cfg: &AutoLock, now_ms: u64, system_idle_ms: u64, look: &Look) -> Vec<SessionId> {
        let due: Vec<_> = self
            .sessions
            .values()
            .filter(|s| s.state == State::Unprotected)
            .filter(|s| {
                let is_region = matches!(s.target, Target::Region { .. });
                auto_lock_due(cfg, now_ms, s.unlocked_at_ms.unwrap_or(now_ms), s.inactive_since_ms, s.foreground, system_idle_ms, is_region)
            })
            .map(|s| s.id)
            .collect();
        due.into_iter().filter(|id| self.lock(*id, look).is_ok()).collect()
    }
}

/// Whether an unlocked session should lock again.
///
/// * `SystemIdle`: no keyboard or mouse input anywhere for the timeout.
/// * `AppInactive`: the protected window hasn't been the foreground window
///   for the timeout. Regions have no app, so they always use system idle.
///
/// The timeout is counted from the unlock at the earliest, so unlocking never
/// re-locks instantly because of earlier idleness.
pub fn auto_lock_due(
    cfg: &AutoLock,
    now_ms: u64,
    unlocked_at_ms: u64,
    inactive_since_ms: Option<u64>,
    foreground: bool,
    system_idle_ms: u64,
    is_region: bool,
) -> bool {
    let Some(after) = cfg.after_secs else { return false };
    let after_ms = after as u64 * 1000;
    let since_unlock = now_ms.saturating_sub(unlocked_at_ms);
    if since_unlock < after_ms {
        return false;
    }
    match (cfg.basis, is_region) {
        (AutoLockBasis::SystemIdle, _) | (_, true) => system_idle_ms >= after_ms,
        (AutoLockBasis::AppInactive, false) => {
            if foreground {
                return false;
            }
            let since = inactive_since_ms.unwrap_or(unlocked_at_ms).max(unlocked_at_ms);
            now_ms.saturating_sub(since) >= after_ms
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
        fail_cover: Mutex<bool>,
    }

    struct Host(Arc<Recorder>);

    impl OverlayHost for Host {
        fn cover(&self, id: SessionId, _: &Target, _: &Look) -> Result<(), String> {
            self.0.calls.lock().unwrap().push(format!("cover {id}"));
            if *self.0.fail_cover.lock().unwrap() { Err("no overlay".into()) } else { Ok(()) }
        }
        fn uncover(&self, id: SessionId) {
            self.0.calls.lock().unwrap().push(format!("uncover {id}"));
        }
        fn dispose(&self, id: SessionId) {
            self.0.calls.lock().unwrap().push(format!("dispose {id}"));
        }
        fn set_look(&self, id: SessionId, _: &Look) {
            self.0.calls.lock().unwrap().push(format!("look {id}"));
        }
    }

    fn setup() -> (Manager, Arc<Recorder>) {
        let rec = Arc::new(Recorder::default());
        (Manager::new(Box::new(Host(rec.clone()))), rec)
    }

    fn look() -> Look {
        Look { render: RenderMode::Blackout, blur_strength: 5, color: (0, 0, 0) }
    }

    fn window(hwnd: isize, started: u64) -> Target {
        Target::Window {
            identity: WindowIdentity { hwnd, pid: 42, process_started: started, exe: "C:\\app.exe".into() },
            title: "Doc".into(),
        }
    }

    fn calls(rec: &Recorder) -> Vec<String> {
        std::mem::take(&mut *rec.calls.lock().unwrap())
    }

    fn unlock(m: &mut Manager, id: SessionId) -> Authorized {
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Unlock(id)).unwrap() else { panic!() };
        m.complete_auth(t, AuthGrant::for_test(Purpose::Unlock(id)), 1000).unwrap()
    }

    #[test]
    fn protect_lock_unlock_cycle() {
        let (mut m, rec) = setup();
        let id = m.protect(window(1, 9), &look(), 0, false).unwrap();
        assert_eq!(m.get(id).unwrap().state, State::Locked);
        assert_eq!(calls(&rec), ["cover 1"]);
        assert_eq!(unlock(&mut m, id), Authorized::Unlocked(vec![id]));
        assert_eq!(m.get(id).unwrap().state, State::Unprotected);
        assert_eq!(calls(&rec), ["uncover 1"]);
        // Locking again needs no password and reuses the session.
        m.lock(id, &look()).unwrap();
        assert_eq!(m.get(id).unwrap().state, State::Locked);
        assert_eq!(calls(&rec), ["cover 1"]);
    }

    #[test]
    fn duplicate_requests_make_one_overlay() {
        let (mut m, rec) = setup();
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(1, 9), &look(), 0, false).unwrap();
        assert_eq!(a, b);
        assert_eq!(m.sessions().count(), 1);
        assert_eq!(calls(&rec), ["cover 1"]);
        // Same handle, different process start time = a different window.
        let c = m.protect(window(1, 10), &look(), 0, false).unwrap();
        assert_ne!(a, c);
        let r1 = m.protect(Target::Region { rect: Rect::new(0, 0, 50, 50) }, &look(), 0, false).unwrap();
        let r2 = m.protect(Target::Region { rect: Rect::new(0, 0, 50, 50) }, &look(), 0, false).unwrap();
        assert_eq!(r1, r2);
    }

    #[test]
    fn failed_cover_reports_failure_and_keeps_nothing() {
        let (mut m, rec) = setup();
        *rec.fail_cover.lock().unwrap() = true;
        assert!(m.protect(window(1, 9), &look(), 0, false).is_err());
        assert_eq!(m.sessions().count(), 0);
        assert_eq!(calls(&rec), ["cover 1", "dispose 1"]);
    }

    #[test]
    fn failed_relock_is_an_error_state_not_locked() {
        let (mut m, rec) = setup();
        let id = m.protect(window(1, 9), &look(), 0, false).unwrap();
        unlock(&mut m, id);
        *rec.fail_cover.lock().unwrap() = true;
        assert!(m.lock(id, &look()).is_err());
        assert_eq!(m.get(id).unwrap().state, State::Error);
        assert_eq!(m.protecting_count(), 0);
    }

    #[test]
    fn wrong_password_and_cancel_keep_it_locked() {
        let (mut m, rec) = setup();
        let id = m.protect(window(1, 9), &look(), 0, false).unwrap();
        calls(&rec);
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Unlock(id)).unwrap() else { panic!() };
        assert_eq!(m.get(id).unwrap().state, State::Authenticating);
        m.begin_attempt(t).unwrap();
        m.attempt_failed(t);
        assert_eq!(m.get(id).unwrap().state, State::Locked);
        assert!(m.pending().is_some(), "dialog stays open for a retry");
        assert!(m.cancel_auth(t));
        assert_eq!(m.get(id).unwrap().state, State::Locked);
        assert!(m.pending().is_none());
        assert!(calls(&rec).is_empty(), "overlay untouched");
        // A stale token can't complete anything.
        assert!(m.complete_auth(t, AuthGrant::for_test(Purpose::Unlock(id)), 0).is_err());
        assert_eq!(m.get(id).unwrap().state, State::Locked);
    }

    #[test]
    fn a_grant_for_another_purpose_is_refused() {
        let (mut m, _rec) = setup();
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(2, 9), &look(), 0, false).unwrap();
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Unlock(a)).unwrap() else { panic!() };
        assert!(m.complete_auth(t, AuthGrant::for_test(Purpose::Unlock(b)), 0).is_err());
        assert!(m.complete_auth(t, AuthGrant::for_test(Purpose::UnlockAll), 0).is_err());
        assert_eq!(m.get(a).unwrap().state, State::Locked);
        assert_eq!(m.get(b).unwrap().state, State::Locked);
    }

    #[test]
    fn unlocking_one_leaves_others_locked_and_unlock_all_needs_its_own_grant() {
        let (mut m, _rec) = setup();
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(2, 9), &look(), 0, false).unwrap();
        let c = m.protect(Target::Region { rect: Rect::new(0, 0, 40, 40) }, &look(), 0, false).unwrap();
        unlock(&mut m, a);
        assert_eq!(m.get(b).unwrap().state, State::Locked);
        assert_eq!(m.get(c).unwrap().state, State::Locked);
        let AuthRequest::Opened(t) = m.request_auth(Purpose::UnlockAll).unwrap() else { panic!() };
        assert_eq!(m.complete_auth(t, AuthGrant::for_test(Purpose::UnlockAll), 0).unwrap(), Authorized::Unlocked(vec![b, c]));
        assert_eq!(m.protecting_count(), 0);
    }

    #[test]
    fn only_one_dialog_at_a_time() {
        let (mut m, _rec) = setup();
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(2, 9), &look(), 0, false).unwrap();
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Unlock(a)).unwrap() else { panic!() };
        assert_eq!(m.request_auth(Purpose::Unlock(a)).unwrap(), AuthRequest::AlreadyOpen(t));
        assert_eq!(m.request_auth(Purpose::Unlock(b)).unwrap(), AuthRequest::AlreadyOpen(t));
        assert_eq!(m.get(b).unwrap().state, State::Locked);
    }

    #[test]
    fn removing_needs_auth_only_while_locked() {
        let (mut m, rec) = setup();
        let id = m.protect(window(1, 9), &look(), 0, false).unwrap();
        assert!(m.remove_unprotected(id).is_err());
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Remove(id)).unwrap() else { panic!() };
        calls(&rec);
        assert_eq!(m.complete_auth(t, AuthGrant::for_test(Purpose::Remove(id)), 0).unwrap(), Authorized::Removed(id));
        assert!(m.get(id).is_none());
        assert_eq!(calls(&rec), ["dispose 1"]);
        let id = m.protect(window(3, 9), &look(), 0, false).unwrap();
        unlock(&mut m, id);
        m.remove_unprotected(id).unwrap();
        assert!(m.get(id).is_none());
    }

    #[test]
    fn closed_target_releases_resources_and_its_dialog() {
        let (mut m, rec) = setup();
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(2, 9), &look(), 0, false).unwrap();
        m.request_auth(Purpose::Unlock(a)).unwrap();
        calls(&rec);
        assert!(m.target_gone(a));
        assert!(m.pending().is_none());
        assert_eq!(calls(&rec), ["dispose 1"]);
        assert_eq!(m.get(b).unwrap().state, State::Locked);
        assert!(!m.target_gone(b));
        assert!(!m.target_gone(b), "twice is harmless");
    }

    #[test]
    fn quit_and_reset_end_all_protection() {
        let (mut m, _rec) = setup();
        m.protect(window(1, 9), &look(), 0, false).unwrap();
        let AuthRequest::Opened(t) = m.request_auth(Purpose::Quit).unwrap() else { panic!() };
        assert_eq!(m.complete_auth(t, AuthGrant::for_test(Purpose::Quit), 0).unwrap(), Authorized::Quit);
        assert_eq!(m.sessions().count(), 0);
    }

    #[test]
    fn selection_requires_password_and_is_exclusive() {
        let (mut m, _rec) = setup();
        assert!(m.begin_selection(SelectMode::Window, false).is_err());
        m.begin_selection(SelectMode::Region, true).unwrap();
        assert!(m.begin_selection(SelectMode::Window, true).is_err());
        m.end_selection();
        m.begin_selection(SelectMode::Window, true).unwrap();
    }

    #[test]
    fn blur_fallback_is_visible_in_state() {
        let (mut m, _rec) = setup();
        let blur = Look { render: RenderMode::Blur, ..look() };
        let id = m.protect(window(1, 9), &blur, 0, false).unwrap();
        m.render_fell_back(id, "capture failed".into());
        let s = m.get(id).unwrap();
        assert_eq!((s.render, s.effective_render), (RenderMode::Blur, RenderMode::Blackout));
        assert_eq!(s.state, State::Locked);
    }

    #[test]
    fn auto_lock_rules() {
        let app = AutoLock { after_secs: Some(30), basis: AutoLockBasis::AppInactive };
        let sys = AutoLock { after_secs: Some(30), basis: AutoLockBasis::SystemIdle };
        let never = AutoLock { after_secs: None, basis: AutoLockBasis::SystemIdle };
        // (cfg, now, unlocked_at, inactive_since, foreground, idle, region)
        assert!(!auto_lock_due(&never, 10_000_000, 0, Some(0), false, 10_000_000, false));
        // App basis: in the foreground never locks.
        assert!(!auto_lock_due(&app, 100_000, 0, None, true, 100_000, false));
        // Left the foreground 31 s ago.
        assert!(auto_lock_due(&app, 100_000, 0, Some(69_000), false, 0, false));
        assert!(!auto_lock_due(&app, 100_000, 0, Some(71_000), false, 0, false));
        // Counted from the unlock at the earliest.
        assert!(!auto_lock_due(&app, 100_000, 80_000, Some(0), false, 0, false));
        // System basis looks only at input idleness.
        assert!(auto_lock_due(&sys, 100_000, 0, None, true, 30_000, false));
        assert!(!auto_lock_due(&sys, 100_000, 0, Some(0), false, 29_999, false));
        // Regions have no app: system idle even under the app basis.
        assert!(!auto_lock_due(&app, 100_000, 0, Some(0), false, 1_000, true));
        assert!(auto_lock_due(&app, 100_000, 0, None, false, 31_000, true));
    }

    #[test]
    fn auto_lock_relocks_only_due_sessions() {
        let (mut m, _rec) = setup();
        let cfg = AutoLock { after_secs: Some(30), basis: AutoLockBasis::AppInactive };
        let a = m.protect(window(1, 9), &look(), 0, false).unwrap();
        let b = m.protect(window(2, 9), &look(), 0, false).unwrap();
        m.foreground_changed(Some(b), 0);
        unlock(&mut m, a); // unlocked at 1000, not foreground
        unlock(&mut m, b); // unlocked at 1000, foreground
        assert!(m.auto_lock(&cfg, 20_000, 0, &look()).is_empty());
        assert_eq!(m.auto_lock(&cfg, 31_001, 0, &look()), vec![a]);
        assert_eq!(m.get(b).unwrap().state, State::Unprotected);
        m.foreground_changed(None, 40_000);
        assert!(m.auto_lock(&cfg, 60_000, 0, &look()).is_empty());
        assert_eq!(m.auto_lock(&cfg, 70_001, 0, &look()), vec![b]);
    }
}
