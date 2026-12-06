//! Master password: policy, Argon2id verifier, rate limiting, and the
//! single-use `AuthGrant` that every sensitive privacy action must present.
//!
//! The password itself is never stored, logged or kept longer than one call:
//! only the Argon2id output, its salt and parameters are persisted (through
//! `credential.rs`). Verification re-derives and compares in constant time.

use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub const MIN_LEN: usize = 8;
pub const MAX_LEN: usize = 256;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;

/// Failures allowed before attempts start being delayed.
const FREE_FAILURES: u32 = 4;
const FIRST_LOCKOUT: Duration = Duration::from_secs(30);
const MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);

/// What is stored: an algorithm id, its parameters, salt and derived hash.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Verifier {
    pub algorithm: String,
    pub version: u32,
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
    pub salt: Vec<u8>,
    pub hash: Vec<u8>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier").field("algorithm", &self.algorithm).finish_non_exhaustive()
    }
}

/// Argon2id cost. `DEFAULT` follows current OWASP guidance with headroom
/// (64 MiB, 3 passes); tests use a cheap set so the suite stays fast.
#[derive(Clone, Copy, Debug)]
pub struct Cost {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Cost {
    pub const DEFAULT: Cost = Cost { m_cost_kib: 64 * 1024, t_cost: 3, p_cost: 1 };
    #[cfg(test)]
    pub const TEST: Cost = Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 };
}

/// Why a new password was refused. Messages are shown as-is in the UI.
pub fn validate_new(password: &str, confirm: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("Enter a password.".into());
    }
    if password.trim().is_empty() {
        return Err("The password can't be only spaces.".into());
    }
    let len = password.chars().count();
    if len < MIN_LEN {
        return Err(format!("Use at least {MIN_LEN} characters."));
    }
    if len > MAX_LEN {
        return Err(format!("Use at most {MAX_LEN} characters."));
    }
    if password != confirm {
        return Err("The two passwords don't match.".into());
    }
    Ok(())
}

fn argon(cost: Cost) -> Result<Argon2<'static>, String> {
    let params = Params::new(cost.m_cost_kib, cost.t_cost, cost.p_cost, Some(HASH_LEN))
        .map_err(|e| format!("bad password parameters: {e}"))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

pub fn derive(password: &str, cost: Cost) -> Result<Verifier, String> {
    let mut salt = vec![0u8; SALT_LEN];
    getrandom::fill(&mut salt).map_err(|e| format!("no secure random source: {e}"))?;
    let mut hash = Zeroizing::new(vec![0u8; HASH_LEN]);
    argon(cost)?
        .hash_password_into(password.as_bytes(), &salt, &mut hash)
        .map_err(|e| format!("couldn't hash the password: {e}"))?;
    Ok(Verifier {
        algorithm: "argon2id".into(),
        version: 0x13,
        m_cost_kib: cost.m_cost_kib,
        t_cost: cost.t_cost,
        p_cost: cost.p_cost,
        salt,
        hash: hash.to_vec(),
    })
}

/// True only for the right password. Any malformed record verifies nothing.
pub fn matches(verifier: &Verifier, password: &str) -> bool {
    if verifier.algorithm != "argon2id" || verifier.version != 0x13 || verifier.hash.len() != HASH_LEN {
        return false;
    }
    let cost = Cost { m_cost_kib: verifier.m_cost_kib, t_cost: verifier.t_cost, p_cost: verifier.p_cost };
    let Ok(a) = argon(cost) else { return false };
    let mut out = Zeroizing::new(vec![0u8; HASH_LEN]);
    if a.hash_password_into(password.as_bytes(), &verifier.salt, &mut out).is_err() {
        return false;
    }
    out.as_slice().ct_eq(verifier.hash.as_slice()).into()
}

/// The action a successful authentication is for. A grant opens exactly one
/// of these and is consumed by it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Purpose {
    Unlock(u64),
    UnlockAll,
    Remove(u64),
    /// Apply settings that weaken protection (the pending copy is held by the
    /// service, keyed by this nonce).
    ApplySettings(u64),
    ResetSecurity,
    Quit,
}

impl Purpose {
    pub fn describe(&self) -> &'static str {
        match self {
            Purpose::Unlock(_) => "Unlock this protected area",
            Purpose::UnlockAll => "Unlock all protected areas",
            Purpose::Remove(_) => "Stop protecting this area",
            Purpose::ApplySettings(_) => "Save settings that reduce protection",
            Purpose::ResetSecurity => "Reset screen privacy (removes the password and rules)",
            Purpose::Quit => "Quit Clipet while content is protected",
        }
    }
}

/// Proof that the master password was just entered for `purpose`. It can only
/// be made by `Authenticator::verify` (the field is private to this module),
/// cannot be cloned, and is consumed by the action it authorizes.
#[derive(Debug)]
pub struct AuthGrant {
    purpose: Purpose,
}

impl AuthGrant {
    pub fn purpose(&self) -> &Purpose {
        &self.purpose
    }
    #[cfg(test)]
    pub fn for_test(purpose: Purpose) -> Self {
        AuthGrant { purpose }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    NotConfigured,
    Wrong { attempts_left_before_delay: u32 },
    LockedOut { retry_after: Duration },
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::NotConfigured => write!(f, "No master password is set."),
            VerifyError::Wrong { attempts_left_before_delay: 0 } => {
                write!(f, "Incorrect password. Further attempts will be delayed.")
            }
            VerifyError::Wrong { .. } => write!(f, "Incorrect password."),
            VerifyError::LockedOut { retry_after } => {
                write!(f, "Too many incorrect attempts. Try again in {} s.", retry_after.as_secs().max(1))
            }
        }
    }
}

/// Counts consecutive failures across every purpose. After `FREE_FAILURES`
/// the next attempt must wait 30 s, doubling per further failure up to 15 min.
/// A success resets it. Kept in memory: a restart ends every protected
/// session anyway, so there is nothing a restart would let you unlock faster.
#[derive(Default)]
pub struct RateLimiter {
    failures: u32,
    locked_until: Option<Instant>,
}

impl RateLimiter {
    pub fn check(&self, now: Instant) -> Result<(), Duration> {
        match self.locked_until {
            Some(t) if t > now => Err(t - now),
            _ => Ok(()),
        }
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        if self.failures > FREE_FAILURES {
            let doublings = (self.failures - FREE_FAILURES - 1).min(10);
            let wait = (FIRST_LOCKOUT * (1u32 << doublings)).min(MAX_LOCKOUT);
            self.locked_until = Some(now + wait);
        }
    }

    pub fn record_success(&mut self) {
        self.failures = 0;
        self.locked_until = None;
    }

    pub fn free_attempts_left(&self) -> u32 {
        FREE_FAILURES.saturating_sub(self.failures)
    }
}

/// Verifies passwords against the stored verifier and issues grants.
#[derive(Default)]
pub struct Authenticator {
    limiter: RateLimiter,
}

/// The outcome of one Argon2id comparison. Only `prove` makes one, so a grant
/// can't be issued without a real check. Computing it takes ~0.1–0.3 s and is
/// done without holding any lock; `Authenticator::conclude` then applies the
/// rate limiter.
pub struct Proof(bool);

pub fn prove(verifier: &Verifier, password: &str) -> Proof {
    Proof(matches(verifier, password))
}

impl Authenticator {
    /// Refuses up front while a delay is running (without checking anything).
    pub fn precheck(&self, now: Instant) -> Result<(), VerifyError> {
        self.limiter.check(now).map_err(|retry_after| VerifyError::LockedOut { retry_after })
    }

    pub fn conclude(&mut self, proof: Proof, purpose: Purpose, now: Instant) -> Result<AuthGrant, VerifyError> {
        self.precheck(now)?;
        if proof.0 {
            self.limiter.record_success();
            Ok(AuthGrant { purpose })
        } else {
            self.limiter.record_failure(now);
            match self.limiter.check(now) {
                Err(retry_after) => Err(VerifyError::LockedOut { retry_after }),
                Ok(()) => Err(VerifyError::Wrong { attempts_left_before_delay: self.limiter.free_attempts_left() }),
            }
        }
    }

    #[cfg(test)]
    pub fn verify(
        &mut self,
        verifier: Option<&Verifier>,
        password: &str,
        purpose: Purpose,
        now: Instant,
    ) -> Result<AuthGrant, VerifyError> {
        let Some(verifier) = verifier else { return Err(VerifyError::NotConfigured) };
        self.precheck(now)?;
        self.conclude(prove(verifier, password), purpose, now)
    }

    pub fn retry_after(&self, now: Instant) -> Option<Duration> {
        self.limiter.check(now).err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_and_wrong_passwords() {
        let v = derive("correct horse", Cost::TEST).unwrap();
        assert!(matches(&v, "correct horse"));
        assert!(!matches(&v, "correct hors"));
        assert!(!matches(&v, "Correct horse"));
        assert!(!matches(&v, ""));
    }

    #[test]
    fn salts_are_unique_and_nothing_plaintext_is_stored() {
        let a = derive("same password", Cost::TEST).unwrap();
        let b = derive("same password", Cost::TEST).unwrap();
        assert_ne!(a.salt, b.salt);
        assert_ne!(a.hash, b.hash);
        let json = serde_json::to_string(&a).unwrap();
        assert!(!json.contains("same password"));
        assert!(!format!("{a:?}").contains("same password"));
        assert_eq!(a.algorithm, "argon2id");
    }

    #[test]
    fn tampered_records_never_verify() {
        let mut v = derive("password1", Cost::TEST).unwrap();
        v.algorithm = "plain".into();
        assert!(!matches(&v, "password1"));
        let mut v = derive("password1", Cost::TEST).unwrap();
        v.hash.pop();
        assert!(!matches(&v, "password1"));
        let mut v = derive("password1", Cost::TEST).unwrap();
        v.m_cost_kib = 0;
        assert!(!matches(&v, "password1"));
    }

    #[test]
    fn policy() {
        assert!(validate_new("", "").is_err());
        assert!(validate_new("        ", "        ").is_err());
        assert!(validate_new("short", "short").is_err());
        assert!(validate_new("longenough", "longenougH").is_err());
        assert!(validate_new(&"x".repeat(MAX_LEN + 1), &"x".repeat(MAX_LEN + 1)).is_err());
        assert!(validate_new("longenough", "longenough").is_ok());
        assert!(validate_new("ពាក្យសម្ងាត់ខ្ញុំ", "ពាក្យសម្ងាត់ខ្ញុំ").is_ok());
    }

    #[test]
    fn grants_carry_their_purpose() {
        let v = derive("password1", Cost::TEST).unwrap();
        let mut auth = Authenticator::default();
        let now = Instant::now();
        let g = auth.verify(Some(&v), "password1", Purpose::Unlock(7), now).unwrap();
        assert_eq!(g.purpose(), &Purpose::Unlock(7));
        assert_eq!(auth.verify(None, "password1", Purpose::Quit, now).unwrap_err(), VerifyError::NotConfigured);
    }

    #[test]
    fn rate_limiting_delays_then_resets_on_success() {
        let v = derive("password1", Cost::TEST).unwrap();
        let mut auth = Authenticator::default();
        let t0 = Instant::now();
        for left in (0..FREE_FAILURES).rev() {
            assert_eq!(
                auth.verify(Some(&v), "nope", Purpose::UnlockAll, t0).unwrap_err(),
                VerifyError::Wrong { attempts_left_before_delay: left }
            );
        }
        // The 5th failure starts a 30 s delay, during which even the right
        // password is refused without being checked.
        assert!(matches!(auth.verify(Some(&v), "nope", Purpose::UnlockAll, t0), Err(VerifyError::LockedOut { .. })));
        assert!(matches!(
            auth.verify(Some(&v), "password1", Purpose::UnlockAll, t0 + Duration::from_secs(10)),
            Err(VerifyError::LockedOut { .. })
        ));
        let t1 = t0 + Duration::from_secs(31);
        // Another failure doubles the wait.
        assert!(matches!(
            auth.verify(Some(&v), "nope", Purpose::UnlockAll, t1),
            Err(VerifyError::LockedOut { retry_after }) if retry_after == Duration::from_secs(60)
        ));
        let t2 = t1 + Duration::from_secs(61);
        assert!(auth.verify(Some(&v), "password1", Purpose::UnlockAll, t2).is_ok());
        assert_eq!(auth.retry_after(t2), None);
        assert!(matches!(auth.verify(Some(&v), "nope", Purpose::UnlockAll, t2), Err(VerifyError::Wrong { .. })));
    }

    #[test]
    fn lockout_is_capped() {
        let mut l = RateLimiter::default();
        let t = Instant::now();
        for _ in 0..40 {
            l.record_failure(t);
        }
        assert_eq!(l.check(t).unwrap_err(), MAX_LOCKOUT);
    }
}
