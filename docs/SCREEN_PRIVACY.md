# Screen Privacy (Windows)

Password-protected overlays that hide a chosen window, or a fixed part of the screen, while
everything else stays usable. Locking never asks for a password; unlocking always does.

**Status: implemented, type-checked for Windows, and unit/UI tested on macOS. It has not yet been
run on a Windows PC.** Everything in [Manual Windows tests](#manual-windows-tests) is unverified
until someone runs it there.

## What it is, and what it isn't

Screen Privacy is a visual cover. It is not encryption and not access control.

- The protected app keeps running untouched. Clipet never injects code into it, suspends it or
  changes its windows.
- Anyone who can end Clipet (Task Manager, signing out, a crash) removes every overlay with it.
- Other processes, screen readers and keyboard shortcuts may still reach the app underneath. See
  [Limitations](#limitations).

## Using it

| Action | Tray → Screen Privacy | Default shortcut | Password |
|---|---|---|---|
| Protect a window | Protect Window | Ctrl+Alt+B | no |
| Protect a screen region | Protect Region | Ctrl+Alt+R | no |
| Lock everything that is unlocked | Lock All | Ctrl+Alt+L | no |
| Unlock (one area → asks for it, several → opens the list) | Unlock Protected Area… | Ctrl+Alt+U | yes |
| Unlock everything | Unlock All… | | yes |
| Stop protecting a locked area | Manage Protected Areas… → Remove… | | yes |
| Quit Clipet while something is locked | Quit Clipet | | yes |

The first time, Clipet asks for a master password (at least 8 characters, confirmed, with a
show/hide toggle).

- **Window:** hover to highlight a window (icon, title and app are shown), click it, then click it
  again or press Enter. Esc, a right-click or switching away cancels. Windows can also be picked
  from **Manage Protected Areas → Choose from List…**.
- **Region:** drag a rectangle (its size is shown while dragging), then click inside it or press
  Enter. Drag again to redo. Works across monitors, including ones left of or above the main one.
- **Unlock:** click **Unlock** on the overlay (or press Enter/Space when the overlay has the
  keyboard). The overlay stays up while the dialog is open. Enter submits, Esc cancels. A wrong
  password leaves everything locked; after 4 wrong attempts each further attempt waits 30 s,
  doubling up to 15 min.
- An unlocked area stays in the list and can be locked again with **Lock** (no password).
  Unlocking one area never unlocks another.

### Window vs. region

| | Window | Region |
|---|---|---|
| Follows | the window: move, resize, maximize, snap, other monitor | nothing: fixed desktop coordinates |
| Stacking | directly above its window; other apps in front cover both | always on top |
| Minimized / other virtual desktop | overlay hidden, still locked; back on restore | n/a |
| Blur | yes | blackout only (see [Decisions](#decisions)) |
| Ends when | the window closes | removed by you |

## Settings (Manage Protected Areas → Settings)

- **Overlay:** Blur (strength 1–10) or Blackout, and the color (blackout color and blur tint).
- **Lock again automatically:** only by hand (default), after 30 s, 1, 5 or 10 min, or a custom time.
  Inactivity is either *the protected app isn't in the foreground* or *no keyboard or mouse input at
  all*. Regions always use the second.
- **Registered apps:** windows of these programs are protected as soon as they appear. Matched by
  full executable path (case-insensitive), never by window title. Added from apps with open windows.
- **Shortcuts:** the four shortcuts above, editable, empty = off. A shortcut that Windows refuses
  (already taken by another app) shows an error next to it.
- **Start Clipet when I sign in to Windows:** the existing autostart (`HKCU\…\Run`, no admin).
- **Change password:** needs the current password.
- **Reset Screen Privacy:** needs the current password; removes the password, registered apps and
  auto-lock, and stops all protection.

Saving settings that weaken protection asks for the password first: turning auto-lock off, making
it slower or changing what counts as inactivity, and removing or disabling a registered app.
Overlay looks and shortcuts are not security settings.

**Forgotten password:** there is no in-app recovery or default password. Quit Clipet (Task Manager
if something is locked), delete `%APPDATA%\com.clipflow.app\privacy-credential.bin`, and start
Clipet again to set a new one. This needs the same access that ending Clipet already needs.

## Architecture

All code is in `app/src-tauri/src/privacy/` plus `app/src/PrivacyWindow.tsx`.

| Concept (spec) | Where |
|---|---|
| AuthenticationService | `auth.rs`: policy, Argon2id, rate limiter, `AuthGrant` |
| SecureCredentialStore | `credential.rs`: DPAPI-sealed verifier file |
| ProtectionManager | `session.rs`: sessions, lifecycle, the only place that removes protection |
| SettingsService | `settings.rs`: `privacy-settings.json`, "does this weaken protection?" |
| AutoLockService | `session.rs` `auto_lock_due` + 1 s tick in `mod.rs` |
| GlobalHotkeyService | `mod.rs` `register_shortcuts` (existing `tauri-plugin-global-shortcut`) |
| SystemTrayService | `lib.rs` tray submenu + badge (`privacy::badge_icon`) |
| WindowDiscoveryService | `win/discovery.rs` + pure rules in `targets.rs` |
| WindowTrackingService | `win/mod.rs`: WinEvent hooks, reconcile |
| RegionSelectionService | `win/select.rs` + `geometry.rs` |
| OverlayManager | `win/overlay.rs` + pure `layout.rs` |
| BlurRenderer | `win/capture.rs` (PrintWindow) + `blur.rs` (pixels) |

```
 Tauri commands / tray / hotkeys          privacy-overlays thread (Win32 message loop)
 ───────────────────────────────          ─────────────────────────────────────────────
 PrivacyService ──lock──► Manager ──Cmd──► overlays, selection surface, WinEvent hooks,
       ▲                   (state)  (sync    timers ── jobs ──► privacy-capture thread
       │                             reply)                     (PrintWindow → frost)
       └──── privacy-events thread ◄── HostEvent (channel, never a call back) ──┘
             (+ 1 s auto-lock tick)
```

- **Centralized authorization.** Removing protection from a locked session is only reachable through
  `Manager::complete_auth`, which needs an `AuthGrant` for exactly that purpose. Grants can only be
  made by `Authenticator::conclude` from a `Proof` that only `auth::prove` (a real Argon2id check)
  creates, are not `Clone`, and are consumed by the action. Buttons, tray items and shortcuts only
  *request* authentication. One dialog exists at a time; repeated requests re-show it.
- **Lifecycle:** `Locking → Locked → Authenticating → Unlocking → Unprotected`, plus `Error` and
  `Disposed`, as in the diagram at the top of `session.rs`. Wrong password and cancel return to
  `Locked`. A failed cover reports an error and keeps no session claiming protection. Asking to
  protect something already protected reuses the session (no second overlay).
- **No deadlocks by construction:** the service may call the overlay thread synchronously (it
  waits for the overlay to exist before reporting success), but the overlay thread only ever sends
  events over a channel. The service lock is never held while calling Tauri windows or the tray.
  Password hashing runs without the lock; commands are async + `spawn_blocking`, never on the main
  thread.

### Password storage

- Argon2id (RustCrypto `argon2` 0.5), 64 MiB, 3 passes, 1 lane, 16-byte salt from the OS RNG,
  32-byte output. Stored: algorithm id, version, parameters, salt, hash. Verification re-derives and
  compares with `subtle::ConstantTimeEq`.
- The record is sealed with DPAPI (`CryptProtectData`, current user, app-specific entropy) and
  written atomically. A record that exists but can't be opened is an error, never "no password".
- Passwords arrive as `Zeroizing<String>`, are dropped right after hashing, and are never logged or
  serialized. The dialog clears its field after every attempt.

### Overlays

- Native Win32 popups on the overlay thread (not webviews): `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`,
  DWM transitions disabled (no fade-in that would show content), stock black class brush, and a
  synchronous first paint before `cover` returns, so an overlay is opaque from its first frame.
- They swallow every mouse button, wheel and key, answer `WM_MOUSEACTIVATE` with `MA_NOACTIVATE`,
  and ignore `WM_CLOSE`/`SC_CLOSE` (Alt+F4). The only control is **Unlock**, which asks for the
  password. If the paint data can't be read, the overlay paints solid black.
- **Z-order (window mode):** not topmost. Each overlay is inserted directly above its target
  (`GW_HWNDPREV` of the target, adjusted for the topmost band), re-checked on foreground changes,
  move/resize, minimize/restore, cloak/uncloak, and every 500 ms. An app brought in front covers
  both, so unrelated apps are never covered.
- **Tracking:** out-of-context WinEvent hooks, global only for low-volume system events
  (foreground, minimize, move/size end, cloak) and per protected process for
  show/hide/destroy/location. A target is identified by HWND + PID + process start time, and Clipet
  holds a handle to the process, so the PID can't be recycled under it. A closed window or a reused
  handle disposes the session and its hooks.
- **DPI:** the overlay thread is Per-Monitor-V2 aware; everything is in physical pixels, so mixed
  DPI and negative coordinates need no conversion. Overlay text and the button scale with the
  monitor's DPI (`layout.rs`, tested at 100–200 %). `WM_DPICHANGED` only repaints.
- **Display and power changes** (`WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`, resume)
  re-place every overlay; regions return to their desktop coordinates even if Windows moved them
  off a disconnected monitor.

### Blur

- The target window is rendered with `PrintWindow(PW_RENDERFULLCONTENT)` on a separate thread. This
  draws only that window (even when covered), so the overlay can never capture itself and there is
  no feedback loop.
- The raw bitmap is immediately area-averaged down at least 8× (up to 26×), box-blurred three
  times, tinted toward the overlay color and freed. Only the small frosted image is kept, and it is
  never written to disk. The overlay stretches it with `HALFTONE`.
- Until the first frosted frame exists, the overlay is solid. A permanent capture failure switches
  it to blackout and the list says why. Transient ones (busy or moving window) keep the current
  image. A hung app is skipped (`IsHungAppWindow`).
- Refreshes once a second (at most one capture in flight per overlay), immediately after a resize,
  and not at all while minimized or hidden. Blackout does no capturing at all.

## Decisions

- **Native overlays, not webviews.** A WebView2 per overlay costs tens of MB and can't guarantee an
  opaque first frame. GDI is enough to draw a lock, two lines of text and a button.
- **Regions are blackout-only.** Blurring a region means capturing the screen beneath the overlay,
  which on Windows requires `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on the overlay. That
  would also make every screenshot and screen share show the unblurred content, which is worse for
  privacy than a solid cover. Window blur doesn't have this problem because `PrintWindow` captures
  the target alone.
- **Event-driven tracking with a 500 ms safety net.** Hooks are scoped per protected process to
  keep event volume low; the reconcile pass is a few cheap calls per protected window and catches
  anything a hook missed.
- **Rate limiting is in memory.** Restarting Clipet ends all protection anyway, so a persisted
  counter wouldn't protect anything more.

## Limitations

These are inherent to a user-mode visual overlay, or not yet handled. Where Clipet can't protect
something, it fails closed (keeps the overlay or shows blackout) or says so; it never reports
protection that isn't there.

- **Brief exposure on activation.** When a protected window is brought to the front (Alt+Tab,
  taskbar), Windows draws it before Clipet's hook can move the overlay above it: expect up to a
  frame or two. The same applies to restoring from minimized and to a registered app's window
  appearing (the hook fires after it is shown).
- **Keyboard.** Clipet moves the keyboard to the overlay when a locked window becomes active, but
  Windows only allows that when Clipet is allowed to set the foreground window (true after a Clipet
  shortcut, tray action or click; usually false after Alt+Tab to the protected window). When it
  isn't allowed, typing can reach the protected window. Mouse-wheel messages can also reach the
  focused window if "Scroll inactive windows" is off.
- **A protected window can't be moved or resized with the mouse** (its title bar is covered).
  Keyboard snapping (Win+Arrow) works and the overlay follows.
- **Previews and capture:** taskbar thumbnails, Alt+Tab and Task View previews, and tools that
  capture individual windows may show the content. Desktop screenshots show the overlay.
- **Accessibility and automation APIs** (UI Automation, screen readers) and other processes can
  still read the app's content and data.
- **Unsupported:** the secure desktop (UAC, Ctrl+Alt+Del), the lock screen, exclusive full-screen
  apps and games, and elevated windows' blur when Windows refuses `PrintWindow` from a
  non-elevated process (they fall back to blackout). Clipet never asks for admin rights.
- **UWP / Store apps** share `ApplicationFrameHost.exe`, so registering one registers all of them,
  and their blur often comes out black (still unreadable).
- **Remote Desktop:** expected to work inside the session; not tested.
- **Overlapping regions** are independent overlays; unlocking one leaves the other covering the
  overlap.
- **Task View / virtual desktops:** overlays hide while their window is cloaked; behavior during the
  Task View animation is untested.

## Tests

Run from `app/src-tauri` and `app`:

| Suite | Command | Covers | Result here (macOS) |
|---|---|---|---|
| Rust unit | `cargo test --lib privacy` | password right/wrong, unique salts, no plaintext, tampered records, policy, rate limiting and caps, DPAPI-less store roundtrip and damaged record, every lifecycle transition, duplicate requests, cover failure, wrong password/cancel stay locked, grants for the wrong purpose refused, one dialog at a time, independent sessions, unlock-all, remove rules, target closure, quit/reset, auto-lock rules (app/system/region), settings validation and "weakens" rules, geometry (negative coordinates, clipping, DPI, unplugged monitor, capture offset), overlay layout at all sizes/DPIs, blur destroys detail, window eligibility | 46/46 pass |
| Privacy UI | `npm run test:privacy-ui` | setup validation, masking and toggle, dialog focus, wrong password clears field and stays locked, Esc cancels, unlock only the chosen area, Lock without password, blur fallback shown, weakening settings flagged, unsupported platform message | 29/29 pass |
| Existing UI | `npm run test:ui` | regression of the rest of the app | 182/184; the same 2 Device Sync tests fail without these changes |
| Windows type-check | `cargo xwin check --target x86_64-pc-windows-msvc` | the whole Windows host against real Win32 bindings | passes |

Not covered by automated tests (needs Windows): everything in `win/` at runtime.

### Manual Windows tests

None of these have been run yet. Use a build from `npm run tauri build` on Windows (or the CI
installer). For each, note the Windows version and display scaling.

1. **Setup and storage:** first use asks for a password; `%APPDATA%\com.clipflow.app\privacy-credential.bin`
   exists and contains no readable password; copying it to another user account doesn't work.
2. **Window protection** in Chrome, Excel (or Word), VS Code and File Explorer: highlight shows icon
   and title, second click protects, overlay is opaque immediately, text is unreadable with Blur at
   strength 1 and 10, clicks and scrolling don't reach the app, other apps work normally.
3. **Two windows of the same app** (two Chrome windows): protect both; unlock one; the other stays
   locked.
4. **Following:** Win+Arrow snap, maximize/restore, move to another monitor with different scaling,
   minimize/restore (overlay hidden while minimized, back on restore, still locked), close the
   window (row disappears).
5. **Z-order:** with a protected window behind another app, the other app is not covered; bring the
   protected window forward with Alt+Tab and the taskbar and note any flash and whether typing
   reaches it.
6. **Region:** drag across two monitors (one at negative coordinates), at 100 % and 150 %; Esc
   cancels; protected area blocks clicks; outside works.
7. **Authentication:** wrong password stays locked; 5 wrong attempts start the delay; Esc and Alt+F4
   on the dialog keep it locked; Unlock All; Remove… needs the password; Quit while locked needs it.
8. **Blur fallback:** protect a window Windows can't render (e.g. an elevated app such as Task
   Manager): blackout with an explanation in the list.
9. **Shortcuts and tray:** all four shortcuts and all tray items; set a shortcut used by another app
   and check the error; none of them unlock without the password.
10. **Auto-lock and registered apps:** 30 s app-inactive and system-idle; register Notepad, open a
    new Notepad window, it's protected; remove the rule (asks for the password).
11. **Sleep/resume, display changes, unplugging a monitor, Remote Desktop, virtual desktops.**
12. **Resources:** Task Manager CPU/GPU/memory with 0, 1 and 5 protected windows in Blur and
    Blackout; lock/unlock 100 times and check memory and GDI object count don't grow. The debug
    build logs each capture's duration (`privacy: capture … took … ms`).
