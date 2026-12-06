import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { AppWindow, Eye, EyeOff, Lock, LockOpen, SquareDashed, X } from "lucide-react";
import { applyTheme, loadTheme, THEME_STORAGE_KEY } from "./theme";
import "./clipflow.css";

/* Screen privacy window (privacy/mod.rs). One small window with three faces:
   the password dialog (whenever the backend is waiting for one), first-time
   password setup, and the management view (protected areas + settings).
   Every action is decided by the backend; this view only asks and shows. */

type State = "locking" | "locked" | "authenticating" | "unlocking" | "unprotected" | "error" | "disposed";
type Render = "blur" | "blackout";
type Session = {
  id: number;
  kind: "window" | "region";
  label: string;
  detail: string;
  state: State;
  render: Render;
  effective_render: Render;
  note: string | null;
  created_at_ms: number;
  from_rule: boolean;
};
type Shortcuts = { protect_window: string | null; protect_region: string | null; lock_all: string | null; unlock: string | null };
type Rule = { exe_path: string; name: string; enabled: boolean };
type Settings = {
  render: Render;
  blur_strength: number;
  blackout_color: string;
  shortcuts: Shortcuts;
  auto_lock: { after_secs: number | null; basis: "app_inactive" | "system_idle" };
  rules: Rule[];
};
type Status = {
  supported: boolean;
  unsupported_reason: string | null;
  password_set: boolean;
  credential_error: string | null;
  selecting: "window" | "region" | null;
  sessions: Session[];
  settings: Settings;
  shortcut_errors: Record<string, string>;
  retry_after_secs: number | null;
  notice: { error: boolean; text: string } | null;
  autostart: boolean | null;
};
type AuthInfo = { token: number; action: string; target: string | null; retry_after_secs: number | null };
type WindowChoice = { hwnd: number; title: string; app: string };
type RunningApp = { exe_path: string; name: string };

const WIDTH = 520;
const MIN_PASSWORD = 8;

function close() {
  invoke("privacy_close_window").catch(() => {});
}

export default function PrivacyWindow() {
  const [status, setStatus] = useState<Status | null>(null);
  const [auth, setAuth] = useState<AuthInfo | null>(null);
  const [tab, setTab] = useState<"areas" | "settings">("areas");
  const rootRef = useRef<HTMLDivElement>(null);

  async function load() {
    const [s, a] = await Promise.all([invoke<Status>("privacy_status"), invoke<AuthInfo | null>("privacy_auth_get")]);
    setStatus(s);
    setAuth(a);
  }

  useEffect(() => {
    applyTheme(loadTheme());
    const onStorage = (e: StorageEvent) => { if (e.key === THEME_STORAGE_KEY) applyTheme(loadTheme()); };
    window.addEventListener("storage", onStorage);
    load();
    const un1 = listen("clipet://privacy-changed", () => load());
    const un2 = listen<string>("clipet://privacy-tab", (e) => setTab(e.payload === "settings" ? "settings" : "areas"));
    return () => {
      window.removeEventListener("storage", onStorage);
      un1.then((f) => f());
      un2.then((f) => f());
    };
  }, []);

  // Fit the window to the card.
  useLayoutEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    const h = Math.min(760, Math.ceil(el.getBoundingClientRect().height) + 2);
    getCurrentWindow().setSize(new LogicalSize(WIDTH, h)).catch(() => {});
  });

  if (!status) return <div ref={rootRef} className="prompt-card pv-card" />;

  let body;
  if (auth) body = <AuthDialog key={auth.token} info={auth} onChanged={load} />;
  else if (!status.supported) body = <Unsupported reason={status.unsupported_reason} />;
  else if (!status.password_set) body = <Setup status={status} onDone={load} />;
  else body = <Manage status={status} tab={tab} setTab={setTab} />;

  return <div ref={rootRef} className="prompt-card pv-card">{body}</div>;
}

function Header({ title, closable = true }: { title: string; closable?: boolean }) {
  return (
    <div className="prompt-header pv-header">
      <Lock size={15} aria-hidden />
      <span id="pv-title">{title}</span>
      {closable && (
        <button className="pv-close" aria-label="Close" onClick={close}>
          <X size={15} />
        </button>
      )}
    </div>
  );
}

function Unsupported({ reason }: { reason: string | null }) {
  return (
    <>
      <Header title="Screen Privacy" />
      <p className="pv-text">{reason ?? "Screen privacy isn't available here."}</p>
    </>
  );
}

function PasswordField(props: {
  label: string;
  value: string;
  onChange: (v: string) => void;
  autoFocus?: boolean;
  show: boolean;
  onToggle?: () => void;
  autoComplete: string;
  inputRef?: React.Ref<HTMLInputElement>;
}) {
  return (
    <label className="pv-field">
      <span>{props.label}</span>
      <span className="pv-password">
        <input
          ref={props.inputRef}
          type={props.show ? "text" : "password"}
          value={props.value}
          autoFocus={props.autoFocus}
          autoComplete={props.autoComplete}
          spellCheck={false}
          onChange={(e) => props.onChange(e.target.value)}
        />
        {props.onToggle && (
          <button type="button" className="pv-eye" aria-label={props.show ? "Hide password" : "Show password"} onClick={props.onToggle}>
            {props.show ? <EyeOff size={14} /> : <Eye size={14} />}
          </button>
        )}
      </span>
    </label>
  );
}

/** The password dialog. Overlays stay up the whole time; only a correct
 * password (checked by the backend) removes anything. */
function AuthDialog({ info, onChanged }: { info: AuthInfo; onChanged: () => void }) {
  const [password, setPassword] = useState("");
  const [show, setShow] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [wait, setWait] = useState(info.retry_after_secs ?? 0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (wait <= 0) return;
    const t = setTimeout(() => setWait((w) => w - 1), 1000);
    return () => clearTimeout(t);
  }, [wait]);

  async function submit() {
    if (!password || busy || wait > 0) return;
    const value = password;
    setPassword(""); // never keep it around
    setBusy(true);
    setError(null);
    try {
      await invoke("privacy_auth_submit", { token: info.token, password: value });
      onChanged();
    } catch (e) {
      setError(String(e));
      const a = await invoke<AuthInfo | null>("privacy_auth_get").catch(() => null);
      if (!a) onChanged();
      else setWait(a.retry_after_secs ?? 0);
    } finally {
      setBusy(false);
      inputRef.current?.focus();
    }
  }

  function cancel() {
    setPassword("");
    invoke("privacy_auth_cancel", { token: info.token }).finally(onChanged);
  }

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="pv-title"
      className="pv-stack"
      onKeyDown={(e) => {
        if (e.key === "Escape") { e.preventDefault(); cancel(); }
        if (e.key === "Enter" && !e.repeat && (e.target as HTMLElement).tagName !== "BUTTON") { e.preventDefault(); submit(); }
      }}
    >
      <Header title="Enter your password" closable={false} />
      <p className="pv-text">
        {info.action}
        {info.target && <> — <strong>{info.target}</strong></>}
      </p>
      <PasswordField
        label="Master password"
        value={password}
        onChange={(v) => { setPassword(v); setError(null); }}
        autoFocus
        show={show}
        onToggle={() => setShow((s) => !s)}
        autoComplete="current-password"
        inputRef={inputRef}
      />
      {error && <div className="snippet-error" role="alert">{error}</div>}
      {wait > 0 && <div className="pv-hint" aria-live="polite">You can try again in {wait} s.</div>}
      <div className="prompt-footer">
        <span className="prompt-hint">Protected content stays hidden until the password is correct.</span>
        <div className="snippet-actions">
          <button className="icon-btn" onClick={cancel}>Cancel <span className="hint">esc</span></button>
          <button className="icon-btn primary" disabled={busy || !password || wait > 0} onClick={submit}>
            {busy ? "Checking…" : "Unlock"} <span className="hint">↵</span>
          </button>
        </div>
      </div>
    </div>
  );
}

function newPasswordProblem(password: string, confirm: string): string | null {
  if (!password) return "Enter a password.";
  if (!password.trim()) return "The password can't be only spaces.";
  if ([...password].length < MIN_PASSWORD) return `Use at least ${MIN_PASSWORD} characters.`;
  if (password !== confirm) return "The two passwords don't match.";
  return null;
}

function Setup({ status, onDone }: { status: Status; onDone: () => void }) {
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [show, setShow] = useState(false);
  const [tried, setTried] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const problem = newPasswordProblem(password, confirm);

  async function submit() {
    setTried(true);
    if (problem || busy) return;
    setBusy(true);
    try {
      await invoke("privacy_setup_password", { password, confirm });
      setPassword("");
      setConfirm("");
      onDone();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="pv-stack" onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); submit(); } if (e.key === "Escape") close(); }}>
      <Header title="Set up Screen Privacy" />
      <p className="pv-text">
        Cover a window or part of the screen so it can't be read or clicked, while you keep using everything else.
        Locking never needs a password; unlocking always does. Choose a master password first.
      </p>
      {status.credential_error && <div className="snippet-error" role="alert">{status.credential_error}</div>}
      {status.notice && <Notice notice={status.notice} />}
      <PasswordField label="Password" value={password} onChange={setPassword} autoFocus show={show} onToggle={() => setShow((s) => !s)} autoComplete="new-password" />
      <PasswordField label="Confirm password" value={confirm} onChange={setConfirm} show={show} autoComplete="new-password" />
      <div className="pv-hint">At least {MIN_PASSWORD} characters. Clipet can't recover a forgotten password; the Screen Privacy guide explains how to start over.</div>
      {tried && problem && <div className="snippet-error" role="alert">{problem}</div>}
      {error && <div className="snippet-error" role="alert">{error}</div>}
      <div className="prompt-footer">
        <span />
        <button className="icon-btn primary" disabled={busy} onClick={submit}>{busy ? "Saving…" : "Set Password"}</button>
      </div>
    </div>
  );
}

function Notice({ notice }: { notice: { error: boolean; text: string } }) {
  return <div className={notice.error ? "pv-notice error" : "pv-notice"} role={notice.error ? "alert" : "status"}>{notice.text}</div>;
}

const STATE_LABEL: Record<State, string> = {
  locking: "Locking…",
  locked: "Locked",
  authenticating: "Waiting for password",
  unlocking: "Unlocking…",
  unprotected: "Unlocked",
  error: "Not protected",
  disposed: "Closed",
};

function Manage({ status, tab, setTab }: { status: Status; tab: "areas" | "settings"; setTab: (t: "areas" | "settings") => void }) {
  return (
    <div
      className="pv-stack"
      onKeyDown={(e) => {
        if (e.key === "Escape" && !(e.target as HTMLElement).closest("input, select")) { e.preventDefault(); close(); }
      }}
    >
      <Header title="Screen Privacy" />
      <div className="pv-tabs" role="tablist">
        <button role="tab" aria-selected={tab === "areas"} onClick={() => setTab("areas")}>Protected Areas</button>
        <button role="tab" aria-selected={tab === "settings"} onClick={() => setTab("settings")}>Settings</button>
      </div>
      {status.notice && <Notice notice={status.notice} />}
      {tab === "areas" ? <Areas status={status} /> : <SettingsView status={status} />}
    </div>
  );
}

function Areas({ status }: { status: Status }) {
  const [error, setError] = useState<string | null>(null);
  const [choices, setChoices] = useState<WindowChoice[] | null>(null);
  const run = (cmd: string, args?: Record<string, unknown>) => {
    setError(null);
    invoke(cmd, args).catch((e) => setError(String(e)));
  };
  const sessions = status.sessions;
  const anyLocked = sessions.some((s) => s.state === "locked");
  const anyUnlocked = sessions.some((s) => s.state === "unprotected" || s.state === "error");

  return (
    <>
      <div className="pv-actions">
        <button className="icon-btn primary" disabled={!!status.selecting} onClick={() => run("privacy_start_selection", { mode: "window" })}>
          <AppWindow size={14} /> Protect Window
        </button>
        <button className="icon-btn primary" disabled={!!status.selecting} onClick={() => run("privacy_start_selection", { mode: "region" })}>
          <SquareDashed size={14} /> Protect Region
        </button>
        <button className="icon-btn" onClick={() => (choices ? setChoices(null) : invoke<WindowChoice[]>("privacy_list_windows").then(setChoices))}>
          {choices ? "Hide List" : "Choose from List…"}
        </button>
      </div>
      {choices && (
        <ul className="pv-list" aria-label="Open windows">
          {choices.length === 0 && <li className="pv-empty">No windows can be protected right now.</li>}
          {choices.map((c) => (
            <li key={c.hwnd} className="pv-row">
              <div className="pv-row-text">
                <span className="pv-row-title">{c.title}</span>
                <span className="pv-row-detail">{c.app}</span>
              </div>
              <button className="icon-btn" onClick={() => { setChoices(null); run("privacy_protect_window", { hwnd: c.hwnd }); }}>Protect</button>
            </li>
          ))}
        </ul>
      )}
      {error && <div className="snippet-error" role="alert">{error}</div>}

      <ul className="pv-list" aria-label="Protected areas">
        {sessions.length === 0 && <li className="pv-empty">Nothing is protected. Use the buttons above, the tray menu, or the shortcuts.</li>}
        {sessions.map((s) => {
          const locked = s.state === "locked" || s.state === "authenticating";
          return (
            <li key={s.id} className="pv-row">
              <span className={`pv-state ${s.state}`} aria-hidden>{locked ? <Lock size={14} /> : <LockOpen size={14} />}</span>
              <div className="pv-row-text">
                <span className="pv-row-title">{s.label}</span>
                <span className="pv-row-detail">
                  {s.kind === "window" ? "Window" : "Fixed screen region"} · {s.detail} · {STATE_LABEL[s.state]}
                  {locked && ` · ${s.effective_render === "blur" ? "Blurred" : "Blacked out"}`}
                  {s.from_rule && " · Registered app"}
                </span>
                {s.note && <span className="pv-row-note">{s.note}</span>}
              </div>
              <div className="pv-row-actions">
                {s.state === "locked" && <button className="icon-btn" onClick={() => run("privacy_unlock", { id: s.id })}>Unlock…</button>}
                {(s.state === "unprotected" || s.state === "error") && (
                  <button className="icon-btn" onClick={() => run("privacy_lock", { id: s.id })}>{s.state === "error" ? "Retry" : "Lock"}</button>
                )}
                <button className="icon-btn" onClick={() => run("privacy_remove", { id: s.id })}>{locked ? "Remove…" : "Remove"}</button>
              </div>
            </li>
          );
        })}
      </ul>

      <div className="prompt-footer">
        <span className="prompt-hint">Unlocking or removing a locked area asks for your password. Locking never does.</span>
        <div className="snippet-actions">
          <button className="icon-btn" disabled={!anyUnlocked} onClick={() => run("privacy_lock", { id: null })}>Lock All</button>
          <button className="icon-btn" disabled={!anyLocked} onClick={() => run("privacy_unlock", { id: null })}>Unlock All…</button>
        </div>
      </div>
    </>
  );
}

const AUTO_LOCK_PRESETS: { label: string; secs: number | null }[] = [
  { label: "Only when I lock", secs: null },
  { label: "After 30 seconds", secs: 30 },
  { label: "After 1 minute", secs: 60 },
  { label: "After 5 minutes", secs: 300 },
  { label: "After 10 minutes", secs: 600 },
];

const SHORTCUT_LABELS: [keyof Shortcuts, string][] = [
  ["protect_window", "Protect a window"],
  ["protect_region", "Protect a region"],
  ["lock_all", "Lock all"],
  ["unlock", "Unlock"],
];

function SettingsView({ status }: { status: Status }) {
  const [draft, setDraft] = useState<Settings>(status.settings);
  const [custom, setCustom] = useState(
    status.settings.auto_lock.after_secs !== null && !AUTO_LOCK_PRESETS.some((p) => p.secs === status.settings.auto_lock.after_secs),
  );
  const [message, setMessage] = useState<{ error: boolean; text: string } | null>(null);
  const [apps, setApps] = useState<RunningApp[] | null>(null);
  const [addApp, setAddApp] = useState("");
  const saved = JSON.stringify(status.settings);
  const dirty = JSON.stringify(draft) !== saved;

  // A save that needed the password applies later: follow the backend.
  useEffect(() => { setDraft(status.settings); }, [saved]);

  const set = (patch: Partial<Settings>) => { setMessage(null); setDraft((d) => ({ ...d, ...patch })); };

  async function save() {
    try {
      const applied = await invoke<boolean>("privacy_save_settings", { settings: draft });
      setMessage(applied ? { error: false, text: "Settings saved." } : { error: false, text: "These changes reduce protection, so they apply after you enter your password." });
    } catch (e) {
      setMessage({ error: true, text: String(e) });
    }
  }

  const presetValue = custom ? "custom" : String(draft.auto_lock.after_secs ?? "off");

  return (
    <>
      <section className="pv-section">
        <h3>Overlay</h3>
        <div className="pv-radio-row" role="radiogroup" aria-label="Overlay style">
          <label><input type="radio" checked={draft.render === "blur"} onChange={() => set({ render: "blur" })} /> Blur</label>
          <label><input type="radio" checked={draft.render === "blackout"} onChange={() => set({ render: "blackout" })} /> Blackout</label>
        </div>
        {draft.render === "blur" && (
          <label className="hs-row">
            <span>Blur strength</span>
            <input type="range" min={1} max={10} value={draft.blur_strength} onChange={(e) => set({ blur_strength: Number(e.target.value) })} aria-valuetext={`${draft.blur_strength} of 10`} />
          </label>
        )}
        <label className="hs-row">
          <span>{draft.render === "blur" ? "Tint and fallback color" : "Color"}</span>
          <input type="color" value={draft.blackout_color} onChange={(e) => set({ blackout_color: e.target.value })} />
        </label>
        <p className="hs-note">Blur works on windows. Screen regions, and windows Windows can't render, use the solid color instead.</p>
      </section>

      <section className="pv-section">
        <h3>Lock again automatically</h3>
        <label className="hs-row">
          <span>Unlocked areas lock</span>
          <select
            value={presetValue}
            onChange={(e) => {
              const v = e.target.value;
              if (v === "custom") { setCustom(true); set({ auto_lock: { ...draft.auto_lock, after_secs: draft.auto_lock.after_secs ?? 120 } }); }
              else { setCustom(false); set({ auto_lock: { ...draft.auto_lock, after_secs: v === "off" ? null : Number(v) } }); }
            }}
          >
            {AUTO_LOCK_PRESETS.map((p) => <option key={p.label} value={p.secs === null ? "off" : String(p.secs)}>{p.label}</option>)}
            <option value="custom">Custom…</option>
          </select>
        </label>
        {custom && (
          <label className="hs-row">
            <span>After (seconds)</span>
            <input type="number" min={1} max={86400} value={draft.auto_lock.after_secs ?? ""} onChange={(e) => set({ auto_lock: { ...draft.auto_lock, after_secs: e.target.value ? Number(e.target.value) : null } })} />
          </label>
        )}
        {draft.auto_lock.after_secs !== null && (
          <div className="pv-radio-col" role="radiogroup" aria-label="Count inactivity as">
            <label><input type="radio" checked={draft.auto_lock.basis === "app_inactive"} onChange={() => set({ auto_lock: { ...draft.auto_lock, basis: "app_inactive" } })} /> when I'm not using the protected app</label>
            <label><input type="radio" checked={draft.auto_lock.basis === "system_idle"} onChange={() => set({ auto_lock: { ...draft.auto_lock, basis: "system_idle" } })} /> when the computer is idle (no keyboard or mouse)</label>
            <p className="hs-note">Screen regions always use computer idle time.</p>
          </div>
        )}
      </section>

      <section className="pv-section">
        <h3>Registered apps</h3>
        <p className="hs-note">Windows of these apps are protected as soon as they open. Apps are matched by their program file, not by window title.</p>
        <ul className="pv-list">
          {draft.rules.length === 0 && <li className="pv-empty">No apps registered.</li>}
          {draft.rules.map((r, i) => (
            <li key={r.exe_path} className="pv-row">
              <input type="checkbox" aria-label={`Protect ${r.name} automatically`} checked={r.enabled} onChange={(e) => set({ rules: draft.rules.map((x, j) => (j === i ? { ...x, enabled: e.target.checked } : x)) })} />
              <div className="pv-row-text">
                <span className="pv-row-title">{r.name}</span>
                <span className="pv-row-detail">{r.exe_path}</span>
              </div>
              <button className="icon-btn" onClick={() => set({ rules: draft.rules.filter((_, j) => j !== i) })}>Remove</button>
            </li>
          ))}
        </ul>
        <div className="pv-actions">
          {apps === null ? (
            <button className="icon-btn" onClick={() => invoke<RunningApp[]>("privacy_running_apps").then(setApps)}>Add an Open App…</button>
          ) : (
            <>
              <select value={addApp} onChange={(e) => setAddApp(e.target.value)} aria-label="App to register">
                <option value="">Choose an app with an open window…</option>
                {apps.filter((a) => !draft.rules.some((r) => r.exe_path.toLowerCase() === a.exe_path.toLowerCase())).map((a) => (
                  <option key={a.exe_path} value={a.exe_path}>{a.name}</option>
                ))}
              </select>
              <button
                className="icon-btn"
                disabled={!addApp}
                onClick={() => {
                  const a = apps.find((x) => x.exe_path === addApp);
                  if (a) set({ rules: [...draft.rules, { exe_path: a.exe_path, name: a.name, enabled: true }] });
                  setAddApp("");
                  setApps(null);
                }}
              >
                Add
              </button>
            </>
          )}
        </div>
      </section>

      <section className="pv-section">
        <h3>Shortcuts</h3>
        {SHORTCUT_LABELS.map(([key, label]) => (
          <div key={key}>
            <label className="hs-row">
              <span>{label}</span>
              <input className="pv-shortcut" placeholder="Off" value={draft.shortcuts[key] ?? ""} onChange={(e) => set({ shortcuts: { ...draft.shortcuts, [key]: e.target.value.trim() ? e.target.value : null } })} />
            </label>
            {status.shortcut_errors[key] && <div className="snippet-error">{status.shortcut_errors[key]}</div>}
          </div>
        ))}
        <p className="hs-note">For example Ctrl+Alt+B. Leave empty to turn a shortcut off. Shortcuts never unlock anything without your password.</p>
      </section>

      {message && <Notice notice={message} />}
      <div className="prompt-footer">
        <span className="prompt-hint">{dirty ? "Unsaved changes" : ""}</span>
        <div className="snippet-actions">
          <button className="icon-btn" disabled={!dirty} onClick={() => { setDraft(status.settings); setMessage(null); }}>Revert</button>
          <button className="icon-btn primary" disabled={!dirty} onClick={save}>Save</button>
        </div>
      </div>

      <section className="pv-section">
        <h3>Startup</h3>
        <label className="hs-check">
          <input
            type="checkbox"
            checked={!!status.autostart}
            disabled={status.autostart === null}
            onChange={(e) => invoke("privacy_set_autostart", { enabled: e.target.checked }).catch((err) => setMessage({ error: true, text: String(err) }))}
          />
          Start Clipet when I sign in to Windows
        </label>
      </section>

      <ChangePassword />

      <section className="pv-section">
        <h3>Reset</h3>
        <p className="hs-note">Removes the master password, registered apps and auto-lock, and stops protecting everything. Needs your current password.</p>
        <button className="icon-btn danger" onClick={() => invoke("privacy_reset").catch((e) => setMessage({ error: true, text: String(e) }))}>Reset Screen Privacy…</button>
      </section>

      <details className="pv-section pv-limits">
        <summary>What this does and doesn't protect</summary>
        <ul>
          <li>It's a visual cover, not encryption. Apps and their data are untouched and still running.</li>
          <li>Taskbar thumbnails, Alt+Tab previews and some screen-capture tools may still show the content underneath.</li>
          <li>If a protected window is brought to the front with Alt+Tab, Windows may not let Clipet take the keyboard back, so typing can reach it.</li>
          <li>Ending Clipet (Task Manager, sign-out, a crash) removes every overlay.</li>
          <li>UAC prompts, the lock screen and exclusive full-screen games can't be covered.</li>
        </ul>
      </details>
    </>
  );
}

function ChangePassword() {
  const [current, setCurrent] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [show, setShow] = useState(false);
  const [message, setMessage] = useState<{ error: boolean; text: string } | null>(null);
  const [busy, setBusy] = useState(false);

  async function submit() {
    const problem = !current ? "Enter your current password." : newPasswordProblem(password, confirm);
    if (problem) return setMessage({ error: true, text: problem });
    setBusy(true);
    try {
      await invoke("privacy_change_password", { current, password, confirm });
      setMessage({ error: false, text: "Password changed." });
    } catch (e) {
      setMessage({ error: true, text: String(e) });
    } finally {
      setCurrent("");
      setPassword("");
      setConfirm("");
      setBusy(false);
    }
  }

  return (
    <section className="pv-section" onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); submit(); } }}>
      <h3>Change password</h3>
      <PasswordField label="Current password" value={current} onChange={setCurrent} show={show} onToggle={() => setShow((s) => !s)} autoComplete="current-password" />
      <PasswordField label="New password" value={password} onChange={setPassword} show={show} autoComplete="new-password" />
      <PasswordField label="Confirm new password" value={confirm} onChange={setConfirm} show={show} autoComplete="new-password" />
      {message && <Notice notice={message} />}
      <div className="pv-actions">
        <button className="icon-btn" disabled={busy} onClick={submit}>{busy ? "Changing…" : "Change Password"}</button>
      </div>
    </section>
  );
}
