//! Rich text representations (HTML, RTF) that travel with a copied text.
//!
//! The history monitor used to record only the plain text of a copy, and
//! paste wrote only plain text back, so lists, code blocks, links and bold
//! copied from a browser or a word processor always arrived flat. Each
//! platform's native rich formats are now captured with the text, stored
//! verbatim (bytes unchanged, under the OS's own format name), and written
//! back with it as one clipboard update.
//!
//! One exception, decided at paste time (`for_paste`): HTML whose look or
//! line breaks exist only in CSS. VS Code's Claude Code panel, for one, copies
//! a single `<span>` with transparent text, a dark background, and line breaks
//! carried only by `white-space: pre-wrap`. Editors that keep the styles show
//! invisible text, and editors that drop them run every line together, while
//! the plain text pastes correctly everywhere. That HTML is still stored, but
//! it is not offered to the destination.
//!
//! Content is never logged; diagnostics name formats and sizes only.

use serde::{Deserialize, Serialize};

/// One native representation: the OS's format name and its exact bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Representation {
    pub format: String,
    #[serde(with = "b64")]
    pub data: Vec<u8>,
}

/// A single format larger than this is not kept (the text still is).
pub const MAX_FORMAT_BYTES: usize = 2 * 1024 * 1024;

#[cfg(target_os = "macos")]
pub const HTML_FORMAT: &str = "public.html";
#[cfg(target_os = "macos")]
pub const RTF_FORMAT: &str = "public.rtf";
#[cfg(windows)]
pub const HTML_FORMAT: &str = "HTML Format";
#[cfg(windows)]
pub const RTF_FORMAT: &str = "Rich Text Format";
#[cfg(not(any(target_os = "macos", windows)))]
pub const HTML_FORMAT: &str = "text/html";
#[cfg(not(any(target_os = "macos", windows)))]
pub const RTF_FORMAT: &str = "text/rtf";

/// The formats captured, in the order they are written back.
pub const CAPTURED_FORMATS: [&str; 2] = [HTML_FORMAT, RTF_FORMAT];

mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(serde::de::Error::custom)
    }
}

/// Stored form (a JSON array). `None` when there is nothing to store.
pub fn encode(reps: &[Representation]) -> Option<String> {
    if reps.is_empty() {
        return None;
    }
    serde_json::to_string(reps).ok()
}

/// Reads the stored form back; anything unreadable counts as no formats, so a
/// damaged record falls back to a plain-text paste instead of failing.
pub fn decode(stored: &str) -> Vec<Representation> {
    serde_json::from_str(stored).unwrap_or_default()
}

/// Formats and sizes, for diagnostics. Never content.
pub fn describe(reps: &[Representation]) -> String {
    if reps.is_empty() {
        return "plain text only".to_string();
    }
    reps.iter()
        .map(|r| format!("{} {}B", r.format, r.data.len()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The HTML a destination would read. On Windows, `HTML Format` (CF_HTML)
/// starts with a header whose StartFragment/EndFragment byte offsets mark the
/// copied part; elsewhere the data is the HTML itself.
pub fn html_fragment(format: &str, data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    if format != "HTML Format" {
        return Some(text.into_owned());
    }
    let offset = |key: &str| -> Option<usize> {
        let start = text.find(key)? + key.len();
        let digits: String = text[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().ok()
    };
    let (start, end) = (offset("StartFragment:")?, offset("EndFragment:")?);
    if start > end || end > data.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&data[start..end]).into_owned())
}

/// Elements that carry line or block structure in HTML itself.
const LINE_ELEMENTS: [&str; 20] = [
    "p", "div", "br", "li", "ul", "ol", "pre", "tr", "td", "th", "table", "h1", "h2", "h3", "h4",
    "h5", "h6", "blockquote", "hr", "dd",
];

#[derive(Debug, PartialEq, Eq)]
pub enum HtmlVerdict {
    /// The HTML adds structure or styling the plain text lacks.
    Keep,
    /// Some text is styled fully transparent: it would paste invisible.
    TransparentText,
    /// Multi-line text whose line breaks exist only in CSS (`white-space`),
    /// which most editors drop on paste, joining every line.
    LineBreaksOnlyInCss,
}

/// Whether HTML can be offered to a destination alongside `plain`.
pub fn judge_html(html: &str, plain: &str) -> HtmlVerdict {
    let lower = html.to_ascii_lowercase();
    if has_transparent_text(&lower) {
        return HtmlVerdict::TransparentText;
    }
    let multi_line = plain.trim().contains('\n');
    if multi_line && !tag_names(&lower).any(|tag| LINE_ELEMENTS.contains(&tag)) {
        return HtmlVerdict::LineBreaksOnlyInCss;
    }
    HtmlVerdict::Keep
}

fn tag_names(lower_html: &str) -> impl Iterator<Item = &str> {
    lower_html.match_indices('<').filter_map(move |(i, _)| {
        let rest = &lower_html[i + 1..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        let name = &rest[..end];
        (!name.is_empty() && name.as_bytes()[0].is_ascii_alphabetic()).then_some(name)
    })
}

/// A `color:` declaration (not `background-color:`) that is fully transparent.
fn has_transparent_text(lower_html: &str) -> bool {
    lower_html.match_indices("color").any(|(i, _)| {
        let before = lower_html[..i].chars().next_back();
        if !matches!(before, None | Some(';' | '"' | '\'' | ' ' | '\t' | '\n' | '{')) {
            return false; // background-color, caret-color, text-decoration-color…
        }
        let rest = lower_html[i + "color".len()..].trim_start();
        let Some(value) = rest.strip_prefix(':') else { return false };
        let value = value.trim_start();
        if value.starts_with("transparent") {
            return true;
        }
        // rgba(r, g, b, 0) / rgb(r g b / 0) / hsla(…, 0)
        let Some(open) = value.find('(') else { return false };
        if open > 5 || !value.starts_with(['r', 'h']) {
            return false;
        }
        let Some(close) = value.find(')') else { return false };
        let args = &value[open + 1..close];
        // Alpha is after "/" (rgb(0 0 0 / 0)) or the 4th comma value.
        let alpha = match args.split_once('/') {
            Some((_, alpha)) => Some(alpha),
            None => (args.split(',').count() == 4).then(|| args.rsplit(',').next().unwrap_or("")),
        };
        alpha.is_some_and(|alpha| {
            matches!(alpha.trim().trim_end_matches('%'), "0" | "0.0" | "0.00" | ".0")
        })
    })
}

/// The representations to write for a paste of `plain`. HTML that would
/// paste worse than the plain text is left out (see the module docs); RTF
/// from the same copy goes with it, since it renders the same styled source.
pub fn for_paste(plain: &str, stored: Vec<Representation>) -> (Vec<Representation>, Option<HtmlVerdict>) {
    let verdict = stored
        .iter()
        .find(|r| r.format == HTML_FORMAT)
        .and_then(|r| html_fragment(&r.format, &r.data))
        .map(|html| judge_html(&html, plain));
    match verdict {
        Some(HtmlVerdict::Keep) | None => (stored, verdict),
        Some(other) => (Vec::new(), Some(other)),
    }
}

// ── Cleaning copies from code editors ──────────────────────────────────────
//
// VS Code (and editors built on it, like Cursor) copies HTML whose every
// element carries the editor theme inline: dark backgrounds, light or
// transparent text, theme fonts and borders. Pasted into Google Slides, Docs
// or a chat box it shows as black highlighted text over the destination's own
// formatting. Clipet rewrites such a copy right after it is made: the text and
// the structure (tables, lists, paragraphs, bold, links, code) stay; every
// colour, font, size, highlight and border goes, so the destination's own
// formatting applies.

/// Where a copy came from, as the browser engine records it (a URL).
pub fn source_url(reps: &[Representation]) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let _ = reps;
        platform::source_url()
    }
    #[cfg(not(target_os = "macos"))]
    {
        // CF_HTML's header carries it: "SourceURL:<url>\r\n".
        let html = reps.iter().find(|r| r.format == "HTML Format")?;
        let header = String::from_utf8_lossy(&html.data[..html.data.len().min(2048)]).into_owned();
        let start = header.find("SourceURL:")? + "SourceURL:".len();
        let url = header[start..].lines().next()?.trim();
        (!url.is_empty()).then(|| url.to_string())
    }
}

/// VS Code and its forks (Cursor, Windsurf…) serve their UI from these
/// schemes, including the Claude Code panel and Markdown preview.
pub fn is_code_editor_source(url: &str) -> bool {
    let url = url.to_ascii_lowercase();
    url.starts_with("vscode-file://") || url.starts_with("vscode-webview://")
}

/// Attributes kept by `strip_styling`, per element. Everything else (style,
/// class, id, color, bgcolor, face, width, border…) is removed.
fn kept_attribute(tag: &str, attribute: &str) -> bool {
    match (tag, attribute) {
        ("a", "href") => true,
        ("td" | "th", "colspan" | "rowspan") => true,
        ("ol", "start") => true,
        ("img", "src" | "alt") => true,
        _ => false,
    }
}

/// Elements whose content is dropped with them.
const DROPPED_WITH_CONTENT: [&str; 5] = ["style", "script", "head", "title", "template"];
/// Elements that only carry styling: removed, their content kept.
const UNWRAPPED: [&str; 7] = ["span", "font", "meta", "colgroup", "col", "o:p", "link"];

/// Removes every presentational part of an HTML fragment, keeping its text
/// and structure. Scripts are dropped and never run (nothing is rendered).
pub fn strip_styling(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        if rest.starts_with("<!--") {
            rest = rest.find("-->").map_or("", |end| &rest[end + 3..]);
            continue;
        }
        let Some(close) = tag_end(rest) else {
            // Not a tag after all ("a < b"): keep it as text.
            out.push_str("&lt;");
            rest = &rest[1..];
            continue;
        };
        let tag = &rest[1..close];
        rest = &rest[close + 1..];
        let closing = tag.starts_with('/');
        let body = tag.trim_start_matches('/');
        let name_end = body.find(|c: char| c.is_whitespace() || c == '/' || c == '>').unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        if name.is_empty() || name.starts_with('!') || name.starts_with('?') {
            continue; // doctype, processing instructions
        }
        if DROPPED_WITH_CONTENT.contains(&name.as_str()) {
            if !closing {
                let end_tag = format!("</{name}");
                let lower = rest.to_ascii_lowercase();
                rest = match lower.find(&end_tag) {
                    Some(at) => rest[at..].find('>').map_or("", |gt| &rest[at + gt + 1..]),
                    None => "",
                };
            }
            continue;
        }
        if UNWRAPPED.contains(&name.as_str()) {
            continue;
        }
        if closing {
            out.push_str(&format!("</{name}>"));
            continue;
        }
        out.push('<');
        out.push_str(&name);
        for (attribute, value) in attributes(&body[name_end..]) {
            if kept_attribute(&name, &attribute) && !value.trim_start().to_ascii_lowercase().starts_with("javascript:") {
                out.push_str(&format!(" {attribute}=\"{}\"", value.replace('"', "&quot;")));
            }
        }
        out.push('>');
    }
    out.push_str(rest);
    out
}

/// Index of the `>` that ends the tag starting at `s[0] == '<'`, honouring
/// quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let second = s[1..].chars().next()?;
    if !(second.is_ascii_alphabetic() || second == '/' || second == '!' || second == '?') {
        return None;
    }
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

/// `name="value"` pairs of a tag's attribute text (names lowercased).
fn attributes(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut chars = text.trim_end_matches('/').char_indices().peekable();
    let text = text.trim_end_matches('/');
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if c.is_whitespace() || c == '=' {
                break;
            }
            end = i + c.len_utf8();
            chars.next();
        }
        let name = text[start..end].to_ascii_lowercase();
        while chars.peek().is_some_and(|&(_, c)| c.is_whitespace()) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek().is_some_and(|&(_, c)| c == '=') {
            chars.next();
            while chars.peek().is_some_and(|&(_, c)| c.is_whitespace()) {
                chars.next();
            }
            match chars.peek().map(|&(_, c)| c) {
                Some(q @ ('"' | '\'')) => {
                    chars.next();
                    for (_, c) in chars.by_ref() {
                        if c == q {
                            break;
                        }
                        value.push(c);
                    }
                }
                _ => {
                    while let Some(&(_, c)) = chars.peek() {
                        if c.is_whitespace() {
                            break;
                        }
                        value.push(c);
                        chars.next();
                    }
                }
            }
        }
        if !name.is_empty() {
            found.push((name, value));
        }
    }
    found
}

/// Wraps an HTML fragment as Windows' `HTML Format` (CF_HTML), whose header
/// gives byte offsets of the document and the fragment.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn cf_html(fragment: &str, source_url: Option<&str>) -> Vec<u8> {
    let source = source_url.map(|u| format!("SourceURL:{u}\r\n")).unwrap_or_default();
    let header_template = format!(
        "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n{source}"
    );
    let (pre, post) = ("<html><body>\r\n<!--StartFragment-->", "<!--EndFragment-->\r\n</body></html>");
    let start_html = header_template.len();
    let start_fragment = start_html + pre.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + post.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{source}"
    );
    format!("{header}{pre}{fragment}{post}").into_bytes()
}

/// The formats a copy from a code editor should carry instead of the ones it
/// came with: its HTML without styling (or none, when the HTML's line breaks
/// or visibility depended on that styling), and no RTF. `None` when there is
/// no HTML to clean.
pub fn cleaned_editor_copy(plain: &str, reps: &[Representation]) -> Option<Vec<Representation>> {
    let html_rep = reps.iter().find(|r| r.format == HTML_FORMAT)?;
    let fragment = html_fragment(&html_rep.format, &html_rep.data)?;
    if judge_html(&fragment, plain) != HtmlVerdict::Keep {
        return Some(Vec::new()); // plain text only
    }
    let clean = strip_styling(&fragment);
    #[cfg(windows)]
    let data = cf_html(&clean, source_url(reps).as_deref());
    #[cfg(not(windows))]
    let data = format!("<meta charset='utf-8'>{clean}").into_bytes();
    Some(vec![Representation { format: HTML_FORMAT.to_string(), data }])
}

/// A number that changes whenever anything is copied, if the OS has one:
/// NSPasteboard's changeCount, or the Windows clipboard sequence number. Lets
/// the monitor skip reading (and, on Windows, opening) an unchanged clipboard.
pub fn change_token() -> Option<i64> {
    platform::change_token()
}

/// The rich formats on the clipboard right now, if it holds exactly one item.
pub fn read() -> Vec<Representation> {
    platform::read()
}

/// Replaces the clipboard with `text` plus `reps` in one update.
pub fn write(text: &str, reps: &[Representation]) -> Result<(), String> {
    platform::write(text, reps)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{CAPTURED_FORMATS, MAX_FORMAT_BYTES, Representation};
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSData, NSString};

    pub fn change_token() -> Option<i64> {
        Some(NSPasteboard::generalPasteboard().changeCount() as i64)
    }

    /// Chromium-based apps (Chrome, VS Code, Electron) record the page a
    /// copy came from under this type.
    pub fn source_url() -> Option<String> {
        objc2::rc::autoreleasepool(|_| {
            let items = NSPasteboard::generalPasteboard().pasteboardItems()?;
            if items.count() != 1 {
                return None;
            }
            let data = items.objectAtIndex(0).dataForType(&NSString::from_str("org.chromium.source-url"))?;
            String::from_utf8(data.to_vec()).ok()
        })
    }

    pub fn read() -> Vec<Representation> {
        objc2::rc::autoreleasepool(|_| {
            let Some(items) = NSPasteboard::generalPasteboard().pasteboardItems() else {
                return Vec::new();
            };
            // Several items (e.g. a multi-file copy) are not a rich text copy.
            if items.count() != 1 {
                return Vec::new();
            }
            let item = items.objectAtIndex(0);
            CAPTURED_FORMATS
                .iter()
                .filter_map(|format| {
                    let data = item.dataForType(&NSString::from_str(format))?;
                    let bytes = data.to_vec();
                    (!bytes.is_empty() && bytes.len() <= MAX_FORMAT_BYTES).then(|| Representation {
                        format: (*format).to_string(),
                        data: bytes,
                    })
                })
                .collect()
        })
    }

    pub fn write(text: &str, reps: &[Representation]) -> Result<(), String> {
        objc2::rc::autoreleasepool(|_| {
            let item = NSPasteboardItem::new();
            if !item.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString }) {
                return Err("the clipboard refused the text".to_string());
            }
            for rep in reps {
                // A refused extra format still leaves a correct plain-text paste.
                item.setData_forType(&NSData::with_bytes(&rep.data), &NSString::from_str(&rep.format));
            }
            let objects = NSArray::<ProtocolObject<dyn NSPasteboardWriting>>::from_retained_slice(&[
                ProtocolObject::from_retained(item),
            ]);
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            if pasteboard.writeObjects(&objects) {
                Ok(())
            } else {
                Err("the clipboard refused the text".to_string())
            }
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::{CAPTURED_FORMATS, MAX_FORMAT_BYTES, Representation};
    use std::time::Duration;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows::core::HSTRING;

    const CF_UNICODETEXT: u32 = 13;

    pub fn change_token() -> Option<i64> {
        Some(i64::from(unsafe { GetClipboardSequenceNumber() }))
    }

    fn format_id(name: &str) -> u32 {
        unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) }
    }

    /// Holds the clipboard open; closes it on drop, on every path.
    struct Open;
    impl Open {
        /// Another app may hold the clipboard for a moment: retry briefly
        /// (up to ~100 ms) instead of failing.
        fn new() -> Result<Self, String> {
            for _ in 0..10 {
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Ok(Open);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err("the clipboard is in use by another app".to_string())
        }
    }
    impl Drop for Open {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub fn read() -> Vec<Representation> {
        let wanted: Vec<(&str, u32)> = CAPTURED_FORMATS
            .iter()
            .map(|name| (*name, format_id(name)))
            .filter(|(_, id)| *id != 0 && unsafe { IsClipboardFormatAvailable(*id) }.is_ok())
            .collect();
        if wanted.is_empty() {
            return Vec::new(); // nothing rich: don't open the clipboard at all
        }
        let Ok(_open) = Open::new() else { return Vec::new() };
        wanted
            .into_iter()
            .filter_map(|(name, id)| unsafe {
                let handle = GetClipboardData(id).ok()?;
                let memory = HGLOBAL(handle.0);
                let size = GlobalSize(memory);
                if size == 0 || size > MAX_FORMAT_BYTES {
                    return None;
                }
                let ptr = GlobalLock(memory);
                if ptr.is_null() {
                    return None;
                }
                let mut bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                let _ = GlobalUnlock(memory);
                // GlobalSize rounds up; both formats are NUL-terminated text.
                while bytes.last() == Some(&0) {
                    bytes.pop();
                }
                (!bytes.is_empty()).then(|| Representation { format: name.to_string(), data: bytes })
            })
            .collect()
    }

    /// Copies `bytes` (plus `terminator`) into movable global memory that the
    /// clipboard takes ownership of on success.
    unsafe fn put(format: u32, bytes: &[u8], terminator: &[u8]) -> Result<(), String> {
        unsafe {
            let total = bytes.len() + terminator.len();
            let memory = GlobalAlloc(GMEM_MOVEABLE, total.max(1)).map_err(|e| e.to_string())?;
            let ptr = GlobalLock(memory) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(Some(memory));
                return Err("out of memory".to_string());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            std::ptr::copy_nonoverlapping(terminator.as_ptr(), ptr.add(bytes.len()), terminator.len());
            let _ = GlobalUnlock(memory);
            if SetClipboardData(format, Some(HANDLE(memory.0))).is_err() {
                let _ = GlobalFree(Some(memory));
                return Err("the clipboard refused the data".to_string());
            }
            Ok(())
        }
    }

    pub fn write(text: &str, reps: &[Representation]) -> Result<(), String> {
        let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let _open = Open::new()?;
        unsafe {
            EmptyClipboard().map_err(|e| format!("the clipboard could not be cleared: {e}"))?;
            put(CF_UNICODETEXT, &utf16, &[0, 0])?;
            for rep in reps {
                let id = format_id(&rep.format);
                if id != 0 {
                    // A refused extra format still leaves a correct plain-text paste.
                    let _ = put(id, &rep.data, &[0]);
                }
            }
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::Representation;
    pub fn change_token() -> Option<i64> {
        None
    }
    pub fn read() -> Vec<Representation> {
        Vec::new()
    }
    pub fn write(text: &str, _reps: &[Representation]) -> Result<(), String> {
        arboard::Clipboard::new()
            .and_then(|mut c| c.set_text(text))
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structure VS Code's Claude Code panel put on the macOS clipboard
    /// (observed live), with the text replaced by a sample.
    const VSCODE_SPAN: &str = "<meta charset='utf-8'><span style=\"color: rgba(0, 0, 0, 0); font-family: -apple-system, &quot;system-ui&quot;, sans-serif; font-size: 13px; caret-color: rgb(191, 191, 191); white-space: pre-wrap; background-color: rgb(32, 33, 34); display: inline !important; float: none;\"># Title\n\n- one\n- two</span>";
    const SAMPLE_PLAIN: &str = "# Title\n\n- one\n- two";

    fn rep(format: &str, data: &str) -> Representation {
        Representation { format: format.to_string(), data: data.as_bytes().to_vec() }
    }

    #[test]
    fn vscode_style_span_is_not_offered_to_the_destination() {
        assert_eq!(judge_html(VSCODE_SPAN, SAMPLE_PLAIN), HtmlVerdict::TransparentText);
        let (reps, verdict) = for_paste(SAMPLE_PLAIN, vec![rep(HTML_FORMAT, VSCODE_SPAN), rep(RTF_FORMAT, "{\\rtf1 x}")]);
        assert!(reps.is_empty(), "plain text only");
        assert_eq!(verdict, Some(HtmlVerdict::TransparentText));
    }

    #[test]
    fn line_breaks_carried_only_by_css_are_detected() {
        let html = "<span style=\"white-space: pre-wrap; color: rgb(20, 20, 20)\">a\nb</span>";
        assert_eq!(judge_html(html, "a\nb"), HtmlVerdict::LineBreaksOnlyInCss);
        // A single line is fine: there are no breaks to lose.
        assert_eq!(judge_html("<span style=\"color:red\">a</span>", "a"), HtmlVerdict::Keep);
    }

    #[test]
    fn structured_and_styled_html_is_kept() {
        let html = "<h3>Notes</h3><ul><li><strong>Paste</strong> keeps lines</li></ul><pre><code>fn x() {}\n</code></pre>";
        assert_eq!(judge_html(html, "Notes\n- Paste keeps lines\nfn x() {}"), HtmlVerdict::Keep);
        // A colored single word (e.g. a red warning) keeps its color.
        assert_eq!(judge_html("<span style=\"color: rgb(200, 0, 0); font-weight: 700\">Stop</span>", "Stop"), HtmlVerdict::Keep);
        // Syntax-highlighted code copied from an editor uses <div>/<br> per line.
        let code = "<div style=\"color: #d4d4d4;background-color: #1e1e1e;white-space: pre;\"><div><span style=\"color: #569cd6;\">let</span> a = 1;</div><div>a += 1;</div></div>";
        assert_eq!(judge_html(code, "let a = 1;\na += 1;"), HtmlVerdict::Keep);
        let (reps, verdict) = for_paste("Notes", vec![rep(HTML_FORMAT, html)]);
        assert_eq!(reps.len(), 1);
        assert_eq!(verdict, Some(HtmlVerdict::Keep));
    }

    #[test]
    fn only_text_color_counts_as_transparent() {
        assert!(!has_transparent_text("<span style=\"background-color: rgba(0, 0, 0, 0); color: rgb(0,0,0)\">x</span>"));
        assert!(!has_transparent_text("<span style=\"caret-color: transparent\">x</span>"));
        assert!(has_transparent_text("<span style=\"color:transparent\">x</span>"));
        assert!(has_transparent_text("<span style=\"color: rgb(0 0 0 / 0)\">x</span>"));
        assert!(!has_transparent_text("<span style=\"color: rgba(0, 0, 0, 0.5)\">x</span>"));
        assert!(!has_transparent_text("<span style=\"color: rgb(0, 0, 0)\">x</span>"));
    }

    #[test]
    fn rtf_without_html_is_kept_as_copied() {
        let (reps, verdict) = for_paste("a\nb", vec![rep(RTF_FORMAT, "{\\rtf1\\ansi a\\par b}")]);
        assert_eq!(reps.len(), 1);
        assert_eq!(verdict, None);
    }

    #[test]
    fn cf_html_fragment_offsets_are_honored() {
        let fragment = "<b>bold</b>";
        let prefix_template = "Version:0.9\r\nStartHTML:SSSSSSSSSS\r\nEndHTML:EEEEEEEEEE\r\nStartFragment:FFFFFFFFFF\r\nEndFragment:GGGGGGGGGG\r\n";
        let body_start = "<html><body><!--StartFragment-->";
        let body_end = "<!--EndFragment--></body></html>";
        let start_html = prefix_template.len();
        let start_fragment = start_html + body_start.len();
        let end_fragment = start_fragment + fragment.len();
        let end_html = end_fragment + body_end.len();
        let header = prefix_template
            .replace("SSSSSSSSSS", &format!("{start_html:010}"))
            .replace("EEEEEEEEEE", &format!("{end_html:010}"))
            .replace("FFFFFFFFFF", &format!("{start_fragment:010}"))
            .replace("GGGGGGGGGG", &format!("{end_fragment:010}"));
        let cf_html = format!("{header}{body_start}{fragment}{body_end}");
        assert_eq!(html_fragment("HTML Format", cf_html.as_bytes()).as_deref(), Some(fragment));
        // Offsets past the end are rejected instead of panicking.
        assert_eq!(html_fragment("HTML Format", b"StartFragment:0000000005\r\nEndFragment:0000009999\r\n"), None);
        assert_eq!(html_fragment("public.html", b"<i>x</i>").as_deref(), Some("<i>x</i>"));
    }

    /// The shape of a table copied out of VS Code's chat panel: every cell and
    /// span carries the dark theme inline (what pasted as black highlights in
    /// Google Slides).
    const VSCODE_TABLE: &str = "<meta charset='utf-8'><table style=\"border-collapse: collapse; color: rgb(204, 204, 204); font-family: -apple-system, system-ui, sans-serif; font-size: 13px; background-color: rgb(32, 33, 34);\"><tbody><tr><td style=\"border: 1px solid rgba(255, 255, 255, 0.69); padding: 4px 8px;\"><span style=\"background-color: rgb(32, 33, 34); color: rgb(204, 204, 204);\">05/12/26</span></td><td style=\"border: 1px solid rgba(255, 255, 255, 0.69);\">[대시보드] FR: 위젯 정렬 순서 저장</td><td class=\"x\" style=\"color: rgb(204, 204, 204)\">완료</td></tr><tr><td style=\"border: 1px solid gray\">08/12/26</td><td>[조직설정] BUG: 빈 조직 선택 시 목록 미표시 (회귀 오류 수정)</td><td>진행</td></tr></tbody></table>";

    #[test]
    fn editor_table_keeps_cells_and_text_but_no_styling() {
        let clean = strip_styling(VSCODE_TABLE);
        assert_eq!(
            clean,
            "<table><tbody><tr><td>05/12/26</td><td>[대시보드] FR: 위젯 정렬 순서 저장</td><td>완료</td></tr><tr><td>08/12/26</td><td>[조직설정] BUG: 빈 조직 선택 시 목록 미표시 (회귀 오류 수정)</td><td>진행</td></tr></tbody></table>"
        );
        let plain = "05/12/26\t[대시보드] FR: 위젯 정렬 순서 저장\t완료\n08/12/26\t[조직설정] BUG: 빈 조직 선택 시 목록 미표시 (회귀 오류 수정)\t진행";
        let reps = vec![rep(HTML_FORMAT, VSCODE_TABLE)];
        let cleaned = cleaned_editor_copy(plain, &reps).unwrap();
        assert_eq!(cleaned.len(), 1);
        let html = html_fragment(&cleaned[0].format, &cleaned[0].data).unwrap();
        assert!(html.contains("<table><tbody><tr><td>05/12/26</td>"));
        for styling in ["style=", "class=", "rgb(", "font-family", "background"] {
            assert!(!html.contains(styling), "{styling} must be gone");
        }
    }

    #[test]
    fn structure_links_and_code_survive_cleaning() {
        let html = "<h3 style=\"color:#ccc\">Notes</h3><ul style=\"margin:0\"><li><strong style=\"color:red\">Paste</strong> <a href=\"https://example.com\" style=\"color:#3794ff\">link</a></li></ul><pre style=\"background:#1e1e1e\"><code class=\"language-js\">if (a &lt; b) {\n\treturn 1;\n}</code></pre><table><tr><td colspan=\"2\" width=\"80\">x</td></tr></table><ol start=\"3\"><li>c</li></ol>";
        assert_eq!(
            strip_styling(html),
            "<h3>Notes</h3><ul><li><strong>Paste</strong> <a href=\"https://example.com\">link</a></li></ul><pre><code>if (a &lt; b) {\n\treturn 1;\n}</code></pre><table><tr><td colspan=\"2\">x</td></tr></table><ol start=\"3\"><li>c</li></ol>"
        );
    }

    #[test]
    fn cleaning_drops_scripts_styles_comments_and_unsafe_links() {
        let html = "<style>td{color:red}</style><!-- c --><p onclick=\"x()\">a<script>alert(1)</script> b</p><a href=\"javascript:alert(1)\">x</a><img src=\"https://x/y.png\" onerror=\"z()\">";
        assert_eq!(strip_styling(html), "<p>a b</p><a>x</a><img src=\"https://x/y.png\">");
        // Quoted ">" inside an attribute and a lone "<" in text are handled.
        assert_eq!(strip_styling("<td title=\"a>b\" style=\"x\">1 < 2</td>"), "<td>1 &lt; 2</td>");
    }

    #[test]
    fn invisible_or_css_only_line_breaks_become_plain_text() {
        let cleaned = cleaned_editor_copy(SAMPLE_PLAIN, &[rep(HTML_FORMAT, VSCODE_SPAN)]).unwrap();
        assert!(cleaned.is_empty(), "plain text only");
        assert!(cleaned_editor_copy("x", &[rep(RTF_FORMAT, "{\\rtf1 x}")]).is_none(), "nothing to clean without HTML");
    }

    #[test]
    fn code_editor_sources_are_recognized() {
        assert!(is_code_editor_source("vscode-file://vscode-app/Applications/Visual%20Studio%20Code.app/x/workbench.html"));
        assert!(is_code_editor_source("vscode-webview://abc/index.html"));
        assert!(!is_code_editor_source("https://docs.google.com/presentation/d/x"));
        assert!(!is_code_editor_source("https://chatgpt.com/"));
    }

    #[test]
    fn built_cf_html_has_correct_offsets() {
        let fragment = "<table><tr><td>완료 ✅</td></tr></table>";
        let data = cf_html(fragment, Some("vscode-file://vscode-app/x"));
        assert_eq!(html_fragment("HTML Format", &data).as_deref(), Some(fragment));
        let text = String::from_utf8(data.clone()).unwrap();
        let offset = |key: &str| text[text.find(key).unwrap() + key.len()..][..10].parse::<usize>().unwrap();
        assert!(text[offset("StartHTML:")..].starts_with("<html>"));
        assert_eq!(offset("EndHTML:"), data.len());
        #[cfg(windows)]
        assert_eq!(source_url(&[Representation { format: "HTML Format".into(), data }]).as_deref(), Some("vscode-file://vscode-app/x"));
    }

    #[test]
    fn stored_form_round_trips_and_tolerates_damage() {
        let reps = vec![rep("public.html", "<b>é 👩🏽‍💻</b>"), Representation { format: "public.rtf".into(), data: vec![0, 159, 255] }];
        let stored = encode(&reps).unwrap();
        assert_eq!(decode(&stored), reps);
        assert_eq!(encode(&[]), None);
        assert!(decode("not json").is_empty());
        assert!(decode("[{\"format\":\"x\",\"data\":\"!!\"}]").is_empty());
        assert_eq!(describe(&reps), format!("public.html {}B, public.rtf 3B", reps[0].data.len()));
    }
}
