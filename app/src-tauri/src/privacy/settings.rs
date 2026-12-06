//! Screen-privacy preferences, stored as `privacy-settings.json` in the app
//! data directory. No secrets live here (the verifier is in `credential.rs`).

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "privacy-settings.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderMode {
    Blur,
    Blackout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoLockBasis {
    /// The protected window hasn't been in the foreground for the timeout.
    AppInactive,
    /// No keyboard or mouse input anywhere for the timeout.
    SystemIdle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutoLock {
    /// `None`: unlocked areas stay unlocked until locked by hand.
    pub after_secs: Option<u32>,
    pub basis: AutoLockBasis,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shortcuts {
    pub protect_window: Option<String>,
    pub protect_region: Option<String>,
    pub lock_all: Option<String>,
    pub unlock: Option<String>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Shortcuts {
            protect_window: Some("Ctrl+Alt+B".into()),
            protect_region: Some("Ctrl+Alt+R".into()),
            lock_all: Some("Ctrl+Alt+L".into()),
            unlock: Some("Ctrl+Alt+U".into()),
        }
    }
}

impl Shortcuts {
    pub fn entries(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("protect_window", self.protect_window.as_deref()),
            ("protect_region", self.protect_region.as_deref()),
            ("lock_all", self.lock_all.as_deref()),
            ("unlock", self.unlock.as_deref()),
        ]
    }
}

/// An application whose windows are protected as soon as they appear.
/// Matched by full executable path (case-insensitive), not by window title.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    pub exe_path: String,
    pub name: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacySettings {
    pub render: RenderMode,
    /// 1–10.
    pub blur_strength: u8,
    /// `#rrggbb`, used for blackout and as the blur tint.
    pub blackout_color: String,
    pub shortcuts: Shortcuts,
    pub auto_lock: AutoLock,
    pub rules: Vec<AppRule>,
}

impl Default for PrivacySettings {
    fn default() -> Self {
        PrivacySettings {
            render: RenderMode::Blur,
            blur_strength: 6,
            blackout_color: "#16161c".into(),
            shortcuts: Shortcuts::default(),
            auto_lock: AutoLock { after_secs: None, basis: AutoLockBasis::AppInactive },
            rules: vec![],
        }
    }
}

pub const MAX_AUTO_LOCK_SECS: u32 = 24 * 60 * 60;

pub fn parse_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

fn same_exe(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

impl PrivacySettings {
    pub fn color(&self) -> (u8, u8, u8) {
        parse_color(&self.blackout_color).unwrap_or((22, 22, 28))
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(1..=10).contains(&self.blur_strength) {
            return Err("Blur strength must be between 1 and 10.".into());
        }
        if parse_color(&self.blackout_color).is_none() {
            return Err("Pick a color like #16161c.".into());
        }
        if let Some(s) = self.auto_lock.after_secs {
            if s == 0 || s > MAX_AUTO_LOCK_SECS {
                return Err("The auto-lock time must be between 1 second and 24 hours.".into());
            }
        }
        for (i, r) in self.rules.iter().enumerate() {
            if r.exe_path.trim().is_empty() || !(r.exe_path.contains('\\') || r.exe_path.contains('/')) {
                return Err(format!("“{}” needs the full path to its .exe.", r.name));
            }
            if self.rules[..i].iter().any(|o| same_exe(&o.exe_path, &r.exe_path)) {
                return Err(format!("{} is registered twice.", r.name));
            }
        }
        let mut seen: Vec<String> = vec![];
        for (_, s) in self.shortcuts.entries() {
            if let Some(s) = s {
                let key = s.replace(' ', "").to_lowercase();
                if seen.contains(&key) {
                    return Err(format!("{s} is assigned to two actions."));
                }
                seen.push(key);
            }
        }
        Ok(())
    }

    /// The enabled rule that covers `exe`, if any.
    pub fn rule_for(&self, exe: &str) -> Option<&AppRule> {
        self.rules.iter().find(|r| r.enabled && same_exe(&r.exe_path, exe))
    }

    /// Whether moving from `self` to `new` reduces protection, which needs the
    /// password: turning auto-lock off or making it slower or changing its
    /// basis, and removing or disabling a registered application.
    pub fn weakened_by(&self, new: &PrivacySettings) -> bool {
        let auto = match (self.auto_lock.after_secs, new.auto_lock.after_secs) {
            (Some(_), None) => true,
            (Some(a), Some(b)) => b > a || self.auto_lock.basis != new.auto_lock.basis,
            (None, _) => false,
        };
        let rules = self
            .rules
            .iter()
            .filter(|r| r.enabled)
            .any(|old| new.rule_for(&old.exe_path).is_none());
        auto || rules
    }
}

pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn new(data_dir: &Path) -> Self {
        SettingsStore { path: data_dir.join(FILE_NAME) }
    }

    /// Missing or unreadable settings fall back to defaults (they hold no
    /// security state that a reset could bypass: the password is separate).
    pub fn load(&self) -> PrivacySettings {
        fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<PrivacySettings>(&b).ok())
            .filter(|s| s.validate().is_ok())
            .unwrap_or_default()
    }

    pub fn save(&self, s: &PrivacySettings) -> Result<(), String> {
        s.validate()?;
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(path: &str, enabled: bool) -> AppRule {
        AppRule { exe_path: path.into(), name: "App".into(), enabled }
    }

    #[test]
    fn defaults_are_valid_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("clipet-privacy-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SettingsStore::new(&dir);
        assert_eq!(store.load(), PrivacySettings::default());
        let mut s = PrivacySettings::default();
        s.render = RenderMode::Blackout;
        s.auto_lock.after_secs = Some(60);
        s.rules.push(rule("C:\\Program Files\\App\\app.exe", true));
        store.save(&s).unwrap();
        assert_eq!(SettingsStore::new(&dir).load(), s);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn validation() {
        let ok = PrivacySettings::default();
        assert!(ok.validate().is_ok());
        assert!(PrivacySettings { blur_strength: 0, ..ok.clone() }.validate().is_err());
        assert!(PrivacySettings { blackout_color: "black".into(), ..ok.clone() }.validate().is_err());
        let mut s = ok.clone();
        s.auto_lock.after_secs = Some(0);
        assert!(s.validate().is_err());
        let mut s = ok.clone();
        s.rules = vec![rule("chrome.exe", true)];
        assert!(s.validate().is_err(), "needs a full path");
        s.rules = vec![rule("C:\\a\\Chrome.exe", true), rule("c:\\A\\chrome.EXE", false)];
        assert!(s.validate().is_err(), "duplicate");
        let mut s = ok.clone();
        s.shortcuts.unlock = Some("ctrl+alt+l".into());
        assert!(s.validate().is_err(), "same shortcut twice");
        s.shortcuts.unlock = None;
        assert!(s.validate().is_ok());
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#16161c"), Some((0x16, 0x16, 0x1c)));
        assert_eq!(parse_color("#FFFFFF"), Some((255, 255, 255)));
        assert_eq!(parse_color("16161c"), None);
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("#12345g"), None);
    }

    #[test]
    fn what_counts_as_weakening() {
        let mut base = PrivacySettings::default();
        base.auto_lock.after_secs = Some(60);
        base.rules = vec![rule("C:\\x\\a.exe", true), rule("C:\\x\\b.exe", false)];

        let mut s = base.clone();
        s.render = RenderMode::Blackout;
        s.blur_strength = 1;
        s.shortcuts.lock_all = None;
        assert!(!base.weakened_by(&s), "looks and shortcuts are not security settings");

        let mut s = base.clone();
        s.auto_lock.after_secs = Some(30);
        assert!(!base.weakened_by(&s), "locking sooner is stronger");
        s.auto_lock.after_secs = Some(120);
        assert!(base.weakened_by(&s));
        s.auto_lock.after_secs = None;
        assert!(base.weakened_by(&s));
        let mut s = base.clone();
        s.auto_lock.basis = AutoLockBasis::SystemIdle;
        assert!(base.weakened_by(&s));

        let mut s = base.clone();
        s.rules[0].enabled = false;
        assert!(base.weakened_by(&s));
        let mut s = base.clone();
        s.rules.remove(0);
        assert!(base.weakened_by(&s));
        let mut s = base.clone();
        s.rules.remove(1);
        assert!(!base.weakened_by(&s), "removing a disabled rule changes nothing");
        s.rules.push(rule("C:\\x\\c.exe", true));
        assert!(!base.weakened_by(&s), "adding is stronger");
        let mut s = base.clone();
        s.rules[0].exe_path = "c:\\X\\A.EXE".into();
        assert!(!base.weakened_by(&s), "paths compare case-insensitively");

        let mut off = PrivacySettings::default();
        off.auto_lock.after_secs = None;
        let mut on = off.clone();
        on.auto_lock.after_secs = Some(10);
        assert!(!off.weakened_by(&on));
    }
}
