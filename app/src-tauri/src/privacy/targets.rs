//! Which top-level windows can be protected ("WindowDiscovery" rules).
//! Pure, so the rules are tested on every platform; the Windows host fills
//! `WindowFacts` from Win32 and asks `eligible`.

/// Shell and system surfaces that are never a protection target.
const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "ForegroundStaging",
    "MultitaskingViewFrame",
    "TaskListThumbnailWnd",
];

#[derive(Clone, Debug, Default)]
pub struct WindowFacts<'a> {
    pub visible: bool,
    pub iconic: bool,
    pub cloaked: bool,
    pub tool_window: bool,
    pub app_window: bool,
    pub no_activate: bool,
    pub has_owner: bool,
    pub is_child: bool,
    pub own_process: bool,
    pub title: &'a str,
    pub class: &'a str,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Purpose {
    /// Hover-to-pick: on screen right now, titled.
    Pick,
    /// The window list and registered apps: minimized windows count too,
    /// and (for apps that set their title late) the title may be empty.
    List,
    RuleMatch,
}

pub fn eligible(f: &WindowFacts, purpose: Purpose) -> bool {
    if !f.visible || f.cloaked || f.own_process || f.is_child {
        return false;
    }
    if f.iconic && purpose == Purpose::Pick {
        return false;
    }
    // Same test the taskbar uses: tool windows and owned popups are only
    // listed when they explicitly ask to be (WS_EX_APPWINDOW).
    if (f.tool_window || f.has_owner || f.no_activate) && !f.app_window {
        return false;
    }
    if SHELL_CLASSES.contains(&f.class) {
        return false;
    }
    if f.title.trim().is_empty() && purpose != Purpose::RuleMatch {
        return false;
    }
    // A minimized window's rectangle is meaningless; otherwise skip slivers.
    f.iconic || (f.width >= 40 && f.height >= 30)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal() -> WindowFacts<'static> {
        WindowFacts { visible: true, title: "Budget.xlsx - Excel", class: "XLMAIN", width: 1200, height: 800, ..Default::default() }
    }

    #[test]
    fn ordinary_app_windows_qualify() {
        assert!(eligible(&normal(), Purpose::Pick));
        assert!(eligible(&WindowFacts { class: "Chrome_WidgetWin_1", ..normal() }, Purpose::Pick));
        assert!(eligible(&WindowFacts { class: "CabinetWClass", title: "Downloads", ..normal() }, Purpose::Pick));
    }

    #[test]
    fn excluded_windows() {
        for f in [
            WindowFacts { visible: false, ..normal() },
            WindowFacts { cloaked: true, ..normal() },
            WindowFacts { own_process: true, ..normal() },
            WindowFacts { is_child: true, ..normal() },
            WindowFacts { tool_window: true, ..normal() },
            WindowFacts { has_owner: true, ..normal() },
            WindowFacts { no_activate: true, ..normal() },
            WindowFacts { class: "Shell_TrayWnd", ..normal() },
            WindowFacts { class: "Progman", ..normal() },
            WindowFacts { title: "  ", ..normal() },
            WindowFacts { width: 10, ..normal() },
        ] {
            assert!(!eligible(&f, Purpose::Pick), "{f:?}");
        }
    }

    #[test]
    fn app_window_flag_overrides_tool_and_owner() {
        assert!(eligible(&WindowFacts { tool_window: true, app_window: true, ..normal() }, Purpose::Pick));
        assert!(eligible(&WindowFacts { has_owner: true, app_window: true, ..normal() }, Purpose::Pick));
    }

    #[test]
    fn minimized_and_untitled_depend_on_purpose() {
        let min = WindowFacts { iconic: true, width: 0, height: 0, ..normal() };
        assert!(!eligible(&min, Purpose::Pick));
        assert!(eligible(&min, Purpose::List));
        let untitled = WindowFacts { title: "", ..normal() };
        assert!(!eligible(&untitled, Purpose::List));
        assert!(eligible(&untitled, Purpose::RuleMatch));
    }
}
