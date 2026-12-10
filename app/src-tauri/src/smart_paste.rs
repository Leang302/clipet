//! Smart Paste — fills an existing table cell by cell, in the table's own
//! formatting.
//!
//! Pasting a table into a Google Slides table replaces the cells' formatting
//! with Slides' defaults (verified by the user: big Arial text, full grid
//! borders, no bold dates or green status), whatever styling the copy carries.
//! Text pasted *into* a cell with "Paste without formatting" takes that cell's
//! own style instead. So Smart Paste reads the copied table and, starting in
//! the cell the caret is in, pastes each value without formatting and presses
//! Tab to the next cell, row after row. Header rows of the copy are skipped;
//! empty values just move on. The person's clipboard is put back afterwards.
//!
//! Shortcut: ⌃⌥⌘V (macOS) / Ctrl+Alt+Shift+V (Windows). Content is never
//! logged; diagnostics give row and column counts only.

use crate::{MonitorState, PasteCoordinator, clipboard, rich_clipboard};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[cfg(target_os = "macos")]
pub const SHORTCUT: &str = "Ctrl+Alt+Cmd+V";
#[cfg(not(target_os = "macos"))]
pub const SHORTCUT: &str = "Ctrl+Alt+Shift+V";

/// More than this is almost certainly not a report table.
const MAX_ROWS: usize = 300;
const MAX_COLUMNS: usize = 30;

// ── Reading a table from copied content ────────────────────────────────────

/// Rows of cell values, header rows removed.
pub type Table = Vec<Vec<String>>;

/// The table in a copy: an HTML table first (a copy of a rendered table),
/// then a Markdown table (what AI assistants write), then tab-separated rows
/// (spreadsheets). `None` when the copy holds no table.
pub fn parse_table(plain: &str, html: Option<&str>) -> Option<Table> {
    let table = html
        .and_then(parse_html_table)
        .or_else(|| parse_markdown_table(plain))
        .or_else(|| parse_tsv(plain))?;
    let table: Table = table.into_iter().filter(|row| row.iter().any(|c| !c.is_empty())).collect();
    (!table.is_empty() && table.len() <= MAX_ROWS && table.iter().all(|r| r.len() <= MAX_COLUMNS)).then_some(table)
}

/// Collapses whitespace (line breaks inside a cell become spaces: Enter would
/// start a new paragraph in the destination cell).
fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => entity[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Rows of the first `<table>`; rows inside `<thead>` or made only of `<th>`
/// cells are headers and skipped.
fn parse_html_table(html: &str) -> Option<Table> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<table")?;
    let end = lower[start..].find("</table").map_or(html.len(), |e| start + e);
    let (html, lower) = (&html[start..end], &lower[start..end]);

    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut row_all_th = true;
    let mut in_thead = false;
    let mut cell: Option<String> = None;
    let mut i = 0;
    while i < html.len() {
        if html.as_bytes()[i] == b'<' {
            let close = lower[i..].find('>').map_or(html.len(), |c| i + c);
            let tag = &lower[i + 1..close];
            let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            let closing = tag.starts_with('/');
            match (name.as_str(), closing) {
                ("thead", false) => in_thead = true,
                ("thead", true) => in_thead = false,
                ("tr", false) => {
                    row.clear();
                    row_all_th = true;
                }
                ("tr", true) => {
                    if let Some(text) = cell.take() {
                        row.push(tidy(&decode_entities(&text)));
                    }
                    if !row.is_empty() && !in_thead && !row_all_th {
                        rows.push(std::mem::take(&mut row));
                    }
                    row.clear();
                }
                ("td" | "th", false) => {
                    if let Some(text) = cell.take() {
                        row.push(tidy(&decode_entities(&text)));
                    }
                    if name == "td" {
                        row_all_th = false;
                    }
                    cell = Some(String::new());
                }
                ("td" | "th", true) => {
                    if let Some(text) = cell.take() {
                        row.push(tidy(&decode_entities(&text)));
                    }
                }
                ("br" | "p" | "div" | "li", _) => {
                    if let Some(text) = cell.as_mut() {
                        text.push(' ');
                    }
                }
                _ => {}
            }
            i = close + 1;
            continue;
        }
        let next = lower[i..].find('<').map_or(html.len(), |n| i + n);
        if let Some(text) = cell.as_mut() {
            text.push_str(&html[i..next]);
        }
        i = next;
    }
    (!rows.is_empty()).then_some(rows)
}

/// `| a | b |` rows around a `|---|---|` separator; the row above the
/// separator is the header and is skipped. `\|` is a literal bar; `**bold**`
/// and `` `code` `` markers are removed (the destination formats the cell).
fn parse_markdown_table(plain: &str) -> Option<Table> {
    let lines: Vec<&str> = plain.lines().map(str::trim).collect();
    let is_separator = |line: &str| {
        let cells = split_markdown_row(line);
        line.contains('-')
            && !cells.is_empty()
            && cells.iter().all(|c| {
                let c = c.trim();
                !c.is_empty() && c.trim_matches(':').chars().all(|ch| ch == '-')
            })
    };
    let separator = lines.iter().position(|l| l.starts_with('|') && is_separator(l))?;
    let rows: Table = lines[separator + 1..]
        .iter()
        .take_while(|l| l.starts_with('|'))
        .map(|line| {
            split_markdown_row(line)
                .into_iter()
                .map(|cell| tidy(&cell.replace("**", "").replace("__", "").replace('`', "")))
                .collect()
        })
        .collect();
    (!rows.is_empty()).then_some(rows)
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let inner = line.trim();
    let inner = inner.strip_prefix('|').unwrap_or(inner);
    let inner = inner.strip_suffix('|').filter(|s| !s.ends_with('\\')).unwrap_or(inner);
    let mut cells = vec![String::new()];
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cells.last_mut().unwrap().push('|');
                chars.next();
            }
            '|' => cells.push(String::new()),
            _ => cells.last_mut().unwrap().push(c),
        }
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

/// Tab-separated rows, as spreadsheets copy them (two or more columns).
fn parse_tsv(plain: &str) -> Option<Table> {
    let lines: Vec<&str> = plain.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() || !lines.iter().all(|l| l.contains('\t')) {
        return None;
    }
    Some(lines.iter().map(|l| l.split('\t').map(tidy).collect()).collect())
}

// ── Filling the destination ────────────────────────────────────────────────

/// What the shortcut does, step by step: one value per cell, Tab between
/// cells and between rows (Slides, Docs, PowerPoint and Word move to the next
/// row's first cell). No Tab after the last value, so no row is added.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Paste(String),
    Tab,
}

pub fn plan(table: &Table) -> Vec<Step> {
    let mut steps = Vec::new();
    let cells: Vec<&String> = table.iter().flatten().collect();
    for (i, value) in cells.iter().enumerate() {
        if !value.is_empty() {
            steps.push(Step::Paste((*value).clone()));
        }
        if i + 1 < cells.len() {
            steps.push(Step::Tab);
        }
    }
    steps
}

/// Registers the Smart Paste shortcut.
pub fn register(app: &AppHandle) -> Result<(), String> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
    let shortcut: Shortcut = SHORTCUT.parse().map_err(|_| "invalid Smart Paste shortcut".to_string())?;
    let handle = app.clone();
    app.global_shortcut()
        .on_shortcut(shortcut, move |_app, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                let app = handle.clone();
                std::thread::spawn(move || {
                    if let Err(e) = run(&app) {
                        crate::snippets::diag(&format!("smart paste: not done: {e}"));
                        beep();
                    }
                });
            }
        })
        .map_err(|e| format!("{SHORTCUT} couldn't be registered: {e}"))
}

fn beep() {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "AppKit", kind = "framework")]
        unsafe extern "C" {
            fn NSBeep();
        }
        unsafe { NSBeep() };
    }
}

/// Waits until the shortcut's keys are released: a value pasted while ⌥ or
/// ⌃ is still down would reach the app as a different shortcut.
fn wait_for_modifiers_released() -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while modifiers_held() {
        if Instant::now() >= deadline {
            return Err("the shortcut keys were held down; nothing was pasted".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(40));
    Ok(())
}

#[cfg(target_os = "macos")]
fn modifiers_held() -> bool {
    crate::paste_target::modifiers_held()
}

#[cfg(windows)]
fn modifiers_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
    [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
        .iter()
        .any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } as u16 & 0x8000 != 0)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn modifiers_held() -> bool {
    false
}

/// Sends "paste without formatting" or Tab on the main thread (macOS key
/// codes are looked up through an API that requires it) and waits.
fn send(app: &AppHandle, tab: bool) -> Result<(), String> {
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = sent.send(send_now(tab));
    })
    .map_err(|e| e.to_string())?;
    received.recv_timeout(Duration::from_secs(2)).map_err(|_| "timed out sending keys".to_string())?
}

#[cfg(target_os = "macos")]
fn send_now(tab: bool) -> Result<(), String> {
    if tab { crate::paste_target::post_key(48) } else { crate::paste_target::post_plain_paste_chord() }
}

#[cfg(not(target_os = "macos"))]
fn send_now(tab: bool) -> Result<(), String> {
    use enigo::{Direction::*, Enigo, Key, Keyboard, Settings};
    let mut enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
    let result = if tab {
        enigo.key(Key::Tab, Click)
    } else {
        // Ctrl+Shift+V: paste without formatting (VK_V, layout independent).
        enigo.key(Key::Control, Press)
            .and_then(|_| enigo.key(Key::Shift, Press))
            .and_then(|_| enigo.key(Key::Other(0x56), Click))
    };
    let _ = enigo.key(Key::Shift, Release);
    let _ = enigo.key(Key::Control, Release);
    result.map_err(|e| e.to_string())
}

/// The plain-paste chord is ⌘⇧V / Ctrl+Shift+V; if Clipet's own popup
/// shortcut was set to that, the chord would open Clipet instead.
fn plain_paste_chord_is_free() -> bool {
    let chord: tauri_plugin_global_shortcut::Shortcut =
        if cfg!(target_os = "macos") { "Cmd+Shift+V" } else { "Ctrl+Shift+V" }.parse().expect("valid");
    crate::popup_shortcut::current() != chord
}

pub(crate) fn run(app: &AppHandle) -> Result<(), String> {
    let coordinator = app.state::<Arc<PasteCoordinator>>().inner().clone();
    let monitor = app.state::<Arc<MonitorState>>().inner().clone();
    // One paste at a time; a second press while filling is ignored.
    let Ok(_operation) = coordinator.operation.try_lock() else {
        return Err("a paste is already running".into());
    };
    #[cfg(target_os = "macos")]
    if !crate::accessibility_trusted() {
        return Err("Accessibility permission is needed to paste".into());
    }
    if !plain_paste_chord_is_free() {
        return Err("Clipet's own shortcut is set to the paste-without-formatting keys".into());
    }

    let mut system = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    let original_text = system.get_text().map_err(|_| "the clipboard holds no text table".to_string())?;
    let original_formats = rich_clipboard::read();
    let html = original_formats
        .iter()
        .find(|r| r.format == rich_clipboard::HTML_FORMAT)
        .and_then(|r| rich_clipboard::html_fragment(&r.format, &r.data));
    let table = parse_table(&original_text, html.as_deref()).ok_or("the clipboard holds no table")?;
    let steps = plan(&table);
    crate::snippets::diag(&format!(
        "smart paste: {} rows × {} columns",
        table.len(),
        table.iter().map(Vec::len).max().unwrap_or(0)
    ));

    wait_for_modifiers_released()?;
    let started = Instant::now();
    let mut last_write = None;
    for step in &steps {
        match step {
            Step::Tab => {
                send(app, true)?;
                // Let the editor move the caret into the next cell.
                std::thread::sleep(Duration::from_millis(45));
            }
            Step::Paste(value) => {
                let hash = clipboard::hash_bytes(value.as_bytes());
                if let Ok(mut own) = monitor.last_self_write_hash.lock() {
                    *own = Some(hash); // not recorded in history
                }
                system.set_text(value.clone()).map_err(|e| e.to_string())?;
                last_write = rich_clipboard::change_token();
                send(app, false)?;
                // The page reads the clipboard after it receives the keys;
                // changing it sooner would paste the next value here.
                std::thread::sleep(Duration::from_millis(110));
            }
        }
    }

    // Put the person's copy back, unless they copied something new meanwhile.
    std::thread::sleep(Duration::from_millis(250));
    if last_write.is_none() || rich_clipboard::change_token() == last_write {
        if let Ok(mut own) = monitor.last_self_write_hash.lock() {
            *own = Some(clipboard::hash_bytes(original_text.as_bytes()));
        }
        let _ = rich_clipboard::write(&original_text, &original_formats);
    }
    crate::snippets::diag(&format!(
        "smart paste: filled {} cells in {}ms",
        table.iter().flatten().count(),
        started.elapsed().as_millis()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn markdown_report_skips_the_header_and_keeps_korean_text() {
        let md = "Here is the report:\n\n| 시작일 | 업무내용 | 상태 | 마감일 | 기간 | 메모 |\n|---|---|:---:|---|---|---|\n| 05/12/26 | [대시보드] FR: 위젯 정렬 순서 저장 | **완료** | 08/12/26 | 2일 | UAT |\n| 09/12/26 | [조직설정] BUG: 빈 조직 \\| 목록 | 진행 | 10/12/26 | 2일 | |\n\nDone.";
        let table = parse_table(md, None).unwrap();
        assert_eq!(table, vec![
            row(&["05/12/26", "[대시보드] FR: 위젯 정렬 순서 저장", "완료", "08/12/26", "2일", "UAT"]),
            row(&["09/12/26", "[조직설정] BUG: 빈 조직 | 목록", "진행", "10/12/26", "2일", ""]),
        ]);
    }

    #[test]
    fn html_table_from_the_chat_panel_skips_header_rows() {
        let html = "<meta charset='utf-8'><table><thead><tr><th>시작일</th><th>상태</th></tr></thead><tbody><tr><td><span style=\"color: rgb(204,204,204)\">05/12/26</span></td><td>완료</td></tr><tr><td>09/12/26</td><td>진행 &amp; 검토<br>2차</td></tr></tbody></table>";
        let table = parse_table("ignored", Some(html)).unwrap();
        assert_eq!(table, vec![row(&["05/12/26", "완료"]), row(&["09/12/26", "진행 & 검토 2차"])]);
        // A header made of <th> cells without <thead> is skipped too.
        let html = "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>";
        assert_eq!(parse_table("", Some(html)).unwrap(), vec![row(&["1", "2"])]);
    }

    #[test]
    fn tab_separated_rows_and_unicode_are_kept() {
        let tsv = "27/11/26\t[대시보드] 필터\t완료\r\n04/12/26\tKhmer សួស្តី 👩🏽‍💻\t진행\r\n";
        assert_eq!(parse_table(tsv, None).unwrap(), vec![
            row(&["27/11/26", "[대시보드] 필터", "완료"]),
            row(&["04/12/26", "Khmer សួស្តី 👩🏽‍💻", "진행"]),
        ]);
    }

    #[test]
    fn ordinary_text_is_not_a_table() {
        assert!(parse_table("just a sentence, with commas", None).is_none());
        assert!(parse_table("| not | a table without separator |", None).is_none());
        assert!(parse_table("", Some("<p>no table</p>")).is_none());
    }

    #[test]
    fn plan_moves_with_tab_and_never_adds_a_row_at_the_end() {
        let table = vec![row(&["a", "", "c"]), row(&["d", "e", "f"])];
        let steps = plan(&table);
        assert_eq!(steps, vec![
            Step::Paste("a".into()), Step::Tab, Step::Tab, Step::Paste("c".into()), Step::Tab,
            Step::Paste("d".into()), Step::Tab, Step::Paste("e".into()), Step::Tab, Step::Paste("f".into()),
        ]);
        assert_ne!(steps.last(), Some(&Step::Tab));
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(decode_entities("a &lt;b&gt; &#54616; &#xD55C; &amp;&amp; &bogus; x"), "a <b> 하 한 && &bogus; x");
    }
}
