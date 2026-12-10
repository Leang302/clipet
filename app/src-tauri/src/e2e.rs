//! Live end-to-end paste check, compiled only with `--features e2e` and never
//! part of a shipped build. It drives the real popup → paste path inside the
//! signed app, so it runs with Clipet's own Accessibility permission.
//!
//! Write a command to `<app data>/e2e/cmd`; the result appears in
//! `<app data>/e2e/result`:
//! Every command starts with the title prefix of the test window that must be
//! in front (`paste <prefix> <text>`); otherwise nothing is pressed or pasted,
//! so a person's own windows are never typed into.
//!
//!   `paste <text>` — opens the popup over the frontmost window exactly like
//!   ⌘⇧V, waits like a user choosing an item, pastes `<text>` like Enter, then
//!   reports the target window's title (the test page mirrors its field there).
//!   `flow <text>` — the whole user flow at the keyboard level: copies
//!   `<text>`, presses ⌘⇧V and then Enter as real key events, reports the
//!   title, and removes `<text>` from history again.

use super::*;

pub fn start(app: tauri::AppHandle, monitor: Arc<MonitorState>, coordinator: Arc<PasteCoordinator>) {
    let Ok(dir) = app.path().app_data_dir().map(|d| d.join("e2e")) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(200));
        let Ok(command) = std::fs::read_to_string(dir.join("cmd")) else {
            continue;
        };
        let _ = std::fs::remove_file(dir.join("cmd"));
        let result = run(&app, &monitor, &coordinator, command.trim());
        let _ = std::fs::write(dir.join("result"), result);
    });
}

fn run(
    app: &tauri::AppHandle,
    monitor: &Arc<MonitorState>,
    coordinator: &Arc<PasteCoordinator>,
    command: &str,
) -> String {
    let mut words = command.splitn(3, ' ');
    let (Some(verb), Some(prefix), Some(text)) = (words.next(), words.next(), words.next()) else {
        return format!("expected <verb> <window-title-prefix> <text>: {command}");
    };
    let front = frontmost_application_pid()
        .and_then(paste_target::focused_window)
        .and_then(|w| paste_target::window_title(&w))
        .unwrap_or_default();
    if !front.starts_with(prefix) {
        return format!("refused: the window in front is not the test window ({prefix})");
    }
    if verb == "flow" {
        return flow(app, coordinator, text);
    }
    if verb == "item" {
        return history_item(app, monitor, coordinator, text);
    }
    if verb == "noconflict" {
        return no_conflict(app);
    }
    if verb == "smart" {
        return smart(app, text);
    }
    if verb == "smartkey" {
        return smart_by_shortcut(app, text);
    }
    if verb == "closing" {
        return target_closes(app, monitor, coordinator, text);
    }
    if verb == "type" {
        // A key press in the test page (e.g. to let it open a pop-up window).
        let typed = text.to_string();
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        let _ = app.run_on_main_thread(move || {
            use enigo::{Enigo, Keyboard, Settings};
            if let Ok(mut enigo) = Enigo::new(&Settings::default()) {
                let _ = enigo.text(&typed);
            }
            let _ = sent.send(());
        });
        let _ = received.recv_timeout(Duration::from_secs(3));
        return "typed".to_string();
    }
    if verb != "paste" {
        return format!("unknown command: {command}");
    }
    let mut report = Vec::new();

    let handle = app.clone();
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let _ = app.run_on_main_thread(move || {
        toggle_history_window(&handle);
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(Duration::from_secs(2));
    let target = snapshot_previous_paste_target(coordinator).unwrap_or_default();
    let title = |target: &PasteTarget| {
        target
            .window
            .as_ref()
            .and_then(paste_target::window_title)
            .unwrap_or_else(|| "<none>".into())
    };
    report.push(format!("target pid {:?}, window title before: {}", target.pid, title(&target)));

    // A person reading the list and pressing Enter.
    std::thread::sleep(Duration::from_millis(700));
    let content = text.to_string();
    let pasted = run_paste(app.clone(), monitor.clone(), coordinator.clone(), move |_, _| {
        Ok(PastePlan::Sequential {
            items: vec![PreparedSequentialItem {
                id: "e2e".into(),
                payload: PreparedClipboardPayload::plain_text(content),
            }],
        })
    });
    report.push(format!("paste result: {pasted:?}"));
    std::thread::sleep(Duration::from_millis(800));
    report.push(format!("window title after: {}", title(&target)));
    report.join("\n")
}

/// Sample payloads (safe text) shaped like real copies: `vscode` is the
/// structure VS Code's Claude Code panel puts on the clipboard; `structured`
/// is ordinary rich HTML (lists, code, bold).
fn fixture(name: &str) -> Option<(String, String)> {
    let plain = "# Release notes\n\n- Paste keeps line breaks\n- Lists stay lists\n\nLast line".to_string();
    let html = match name {
        "vscode" => format!(
            "<meta charset='utf-8'><span style=\"color: rgba(0, 0, 0, 0); font-family: -apple-system, sans-serif; font-size: 13px; white-space: pre-wrap; background-color: rgb(32, 33, 34); display: inline !important;\">{plain}</span>"
        ),
        "structured" => "<meta charset='utf-8'><h3>Release notes</h3><ul><li><b>Paste</b> keeps line breaks</li><li>Lists stay lists</li></ul><p>Last line</p>".to_string(),
        _ => return None,
    };
    Some((plain, html))
}

/// `item <prefix> <fixture>`: a real history item with stored HTML, pasted
/// through the same path as choosing it in the popup and pressing Enter.
fn history_item(
    app: &tauri::AppHandle,
    monitor: &Arc<MonitorState>,
    coordinator: &Arc<PasteCoordinator>,
    name: &str,
) -> String {
    let Some((plain, html)) = fixture(name) else {
        return format!("unknown fixture: {name}");
    };
    let Ok(data_dir) = app.path().app_data_dir() else { return "no data dir".into() };
    let conn = db::open(&data_dir);
    let id = format!("e2e-{}", clipboard::uuid_like());
    let hash = clipboard::hash_bytes(plain.as_bytes());
    db::insert_item(&conn, &id, "text", &plain, "e2e", "", 1, &hash);
    let formats = vec![rich_clipboard::Representation { format: rich_clipboard::HTML_FORMAT.into(), data: html.into_bytes() }];
    db::set_rich_formats(&conn, &id, &hash, rich_clipboard::encode(&formats).as_deref());

    let handle = app.clone();
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let _ = app.run_on_main_thread(move || {
        toggle_history_window(&handle);
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    let pasted = execute_paste(app.clone(), monitor.clone(), coordinator.clone(), vec![id.clone()]);
    let elapsed = started.elapsed().as_millis();
    std::thread::sleep(Duration::from_millis(700));
    let target = snapshot_previous_paste_target(coordinator).unwrap_or_default();
    let title = target.window.as_ref().and_then(paste_target::window_title).unwrap_or_else(|| "<none>".into());
    db::delete_item(&conn, &data_dir, &id);
    format!("paste result: {pasted:?} in {elapsed}ms\nwindow title after: {title}")
}

/// `closing <prefix> <marker>`: the window Clipet was opened over closes
/// while the popup is open. Nothing may be pasted into any other window.
fn target_closes(
    app: &tauri::AppHandle,
    monitor: &Arc<MonitorState>,
    coordinator: &Arc<PasteCoordinator>,
    marker: &str,
) -> String {
    let handle = app.clone();
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let _ = app.run_on_main_thread(move || {
        toggle_history_window(&handle);
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(Duration::from_secs(2));
    let target = snapshot_previous_paste_target(coordinator).unwrap_or_default();
    let (Some(pid), Some(window)) = (target.pid, target.window.as_ref()) else {
        return "no target captured".into();
    };
    let closed = paste_target::close_window(window);
    std::thread::sleep(Duration::from_millis(400));
    let before = paste_target::window_titles(pid);
    let content = marker.to_string();
    let pasted = run_paste(app.clone(), monitor.clone(), coordinator.clone(), move |_, _| {
        Ok(PastePlan::Sequential {
            items: vec![PreparedSequentialItem { id: "e2e".into(), payload: PreparedClipboardPayload::plain_text(content) }],
        })
    });
    std::thread::sleep(Duration::from_millis(700));
    let after = paste_target::window_titles(pid);
    if let Some(win) = app.get_webview_window("history") {
        let _ = win.hide();
    }
    format!(
        "closed target: {closed}\npaste result: {pasted:?}\nother windows unchanged: {}\nmarker anywhere: {}",
        before == after,
        after.iter().any(|t| t.contains(marker))
    )
}

/// `smart <prefix> <markdown|html>`: copies a 4-row work report the way an AI
/// assistant writes it (header row included) and runs Smart Paste exactly as
/// its shortcut does, into the focused cell of the test table.
fn smart(app: &tauri::AppHandle, kind: &str) -> String {
    let rows = [
        ["05/12/26", "[대시보드] FR: 위젯 정렬 순서 저장", "완료", "08/12/26", "2일", "UAT"],
        ["05/12/26", "[조직도] FR: 부서 검색 결과 하이라이트", "완료", "08/12/26", "2일", "UAT"],
        ["08/12/26", "[조직설정] SRT: 다중 선택 일괄 이동 기능", "진행", "10/12/26", "3일", "Out Token(Dev)"],
        ["09/12/26", "[조직설정] BUG: 빈 조직 선택 시 목록 미표시 (회귀 오류 수정)", "진행", "10/12/26", "2일", "Out Token(Dev)"],
    ];
    let header = ["시작일", "업무내용", "상태", "마감일", "기간", "메모"];
    let markdown = std::iter::once(format!("| {} |", header.join(" | ")))
        .chain(std::iter::once("|---|---|---|---|---|---|".to_string()))
        .chain(rows.iter().map(|r| format!("| {} |", r.join(" | "))))
        .collect::<Vec<_>>()
        .join("\n");
    let formats = if kind == "html" {
        // A rendered table copied from VS Code's chat: styled, with a header.
        let cells = |r: &[&str], tag: &str| r.iter().map(|c| format!("<{tag} style=\"color: rgb(204,204,204); background-color: rgb(32,33,34)\">{c}</{tag}>")).collect::<String>();
        let html = format!(
            "<meta charset='utf-8'><table><thead><tr>{}</tr></thead><tbody>{}</tbody></table>",
            cells(&header, "th"),
            rows.iter().map(|r| format!("<tr>{}</tr>", cells(r, "td"))).collect::<String>()
        );
        vec![rich_clipboard::Representation { format: rich_clipboard::HTML_FORMAT.into(), data: html.into_bytes() }]
    } else {
        Vec::new()
    };
    let text = if kind == "html" { rows.iter().map(|r| r.join("\t")).collect::<Vec<_>>().join("\n") } else { markdown };
    if let Err(e) = rich_clipboard::write(&text, &formats) {
        return format!("could not copy the report: {e}");
    }
    std::thread::sleep(Duration::from_millis(400));
    let started = Instant::now();
    let result = smart_paste::run(app);
    let elapsed = started.elapsed().as_millis();
    std::thread::sleep(Duration::from_millis(600));
    let pid = frontmost_application_pid();
    let title = pid
        .and_then(paste_target::focused_window)
        .and_then(|w| paste_target::window_title(&w))
        .unwrap_or_default();
    let clipboard_back = arboard::Clipboard::new().ok().and_then(|mut c| c.get_text().ok()) == Some(text);
    format!("smart paste: {result:?} in {elapsed}ms\nclipboard restored: {clipboard_back}\ntitle: {title}")
}

/// `smartkey <prefix> <report|sentence>`: copies a report (or plain prose),
/// then presses the real Smart Paste shortcut ⌃⌥⌘V as key events, holding the
/// modifiers ~300 ms like a person, and reports what landed.
fn smart_by_shortcut(app: &tauri::AppHandle, kind: &str) -> String {
    use enigo::{Direction::*, Key};
    let text = if kind == "sentence" {
        "Just a sentence about the report, not a table.".to_string()
    } else {
        "| 시작일 | 업무내용 | 상태 | 마감일 | 기간 | 메모 |\n|---|---|---|---|---|---|\n| 10/12/26 | [대시보드] BUG: 필터 초기화 후 검색어 유지 오류 | 완료 | 11/12/26 | 1일 | UAT |".to_string()
    };
    if let Err(e) = rich_clipboard::write(&text, &[]) {
        return format!("could not copy: {e}");
    }
    std::thread::sleep(Duration::from_millis(400));
    const V: u32 = 9;
    keys(app, vec![(Key::Control, Press), (Key::Option, Press), (Key::Meta, Press), (Key::Other(V), Click)]);
    std::thread::sleep(Duration::from_millis(300));
    keys(app, vec![(Key::Meta, Release), (Key::Option, Release), (Key::Control, Release)]);
    std::thread::sleep(Duration::from_millis(3000));
    let title = frontmost_application_pid()
        .and_then(paste_target::focused_window)
        .and_then(|w| paste_target::window_title(&w))
        .unwrap_or_default();
    format!("title: {title}")
}

/// `noconflict <prefix> -`: presses ⌘⇧V (apps' "paste without formatting")
/// and reports whether Clipet's popup opened. It must not.
fn no_conflict(app: &tauri::AppHandle) -> String {
    use enigo::{Direction::*, Key};
    const V: u32 = 9;
    keys(app, vec![(Key::Meta, Press), (Key::Shift, Press), (Key::Other(V), Click), (Key::Shift, Release), (Key::Meta, Release)]);
    std::thread::sleep(Duration::from_millis(900));
    let visible = app.get_webview_window("history").and_then(|w| w.is_visible().ok()).unwrap_or(false);
    format!("popup visible after ⌘⇧V: {visible}")
}

/// Posts key events from the main thread (enigo's macOS requirement), with
/// raw key codes so no keyboard-layout lookup is involved.
fn keys(app: &tauri::AppHandle, steps: Vec<(enigo::Key, enigo::Direction)>) {
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let _ = app.run_on_main_thread(move || {
        use enigo::{Enigo, Keyboard, Settings};
        if let Ok(mut enigo) = Enigo::new(&Settings::default()) {
            for (key, direction) in steps {
                let _ = enigo.key(key, direction);
            }
        }
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(Duration::from_secs(2));
}

fn flow(app: &tauri::AppHandle, coordinator: &Arc<PasteCoordinator>, text: &str) -> String {
    use enigo::{Direction::*, Key};
    const V: u32 = 9; // kVK_ANSI_V
    let mut report = Vec::new();
    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
        return format!("could not copy the marker: {e}");
    }
    // Let the history monitor (400 ms poll) record it as the newest item.
    std::thread::sleep(Duration::from_millis(1200));

    // The configured shortcut (⌃⌘V by default).
    keys(app, vec![(Key::Control, Press), (Key::Meta, Press), (Key::Other(V), Click), (Key::Meta, Release), (Key::Control, Release)]);
    std::thread::sleep(Duration::from_millis(900));
    let popup_visible = app
        .get_webview_window("history")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    report.push(format!("popup visible after ⌃⌘V: {popup_visible}"));
    let target = snapshot_previous_paste_target(coordinator).unwrap_or_default();
    let title = |target: &PasteTarget| {
        target
            .window
            .as_ref()
            .and_then(paste_target::window_title)
            .unwrap_or_else(|| "<none>".into())
    };
    report.push(format!("target pid {:?}, window title before: {}", target.pid, title(&target)));
    if let Some(pid) = target.pid {
        report.push(format!("all windows before: {:?}", paste_target::window_titles(pid)));
    }

    // Find the item like a person would: replace the search box's text.
    keys(app, vec![(Key::Meta, Press), (Key::Other(0), Click), (Key::Meta, Release)]); // ⌘A
    let typed = text.to_string();
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let _ = app.run_on_main_thread(move || {
        use enigo::{Enigo, Keyboard, Settings};
        if let Ok(mut enigo) = Enigo::new(&Settings::default()) {
            let _ = enigo.text(&typed);
        }
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(400));
    keys(app, vec![(Key::Return, Click)]);
    std::thread::sleep(Duration::from_millis(1500));
    report.push(format!("window title after Enter: {}", title(&target)));
    if let Some(pid) = target.pid {
        report.push(format!("all windows after: {:?}", paste_target::window_titles(pid)));
    }

    if let Ok(data_dir) = app.path().app_data_dir() {
        let conn = db::open(&data_dir);
        for item in db::list_items(&conn, 50).into_iter().filter(|i| i.content == text) {
            db::delete_item(&conn, &data_dir, &item.id);
        }
        let _ = app.emit("clipflow://new-item", ());
    }
    report.join("\n")
}
