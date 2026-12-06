// Headless UI test for the Screen Privacy window (npm run test:privacy-ui):
// runs the built bundle against an in-page fake of the privacy_* commands.
// It checks the window's behavior only; the real authorization decisions are
// covered by the Rust unit tests in src-tauri/src/privacy.
const http = require("http");
const fs = require("fs");
const path = require("path");
const { chromium } = require(process.env.PW_PATH || "playwright");

const DIST = process.argv[2];
const results = [];
function check(name, ok, detail = "") {
  results.push({ name, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? "  — " + detail : ""}`);
}

const server = http.createServer((req, res) => {
  const url = req.url.split("?")[0];
  const p = path.join(DIST, url === "/" ? "index.html" : decodeURIComponent(url));
  fs.readFile(p, (err, data) => {
    if (err) { res.writeHead(404); res.end(); return; }
    const type = p.endsWith(".js") ? "text/javascript" : p.endsWith(".css") ? "text/css" : "text/html";
    res.writeHead(200, { "Content-Type": type });
    res.end(data);
  });
});

function mockTauri(initial) {
  const calls = [];
  window.__calls = calls;
  const listeners = {};
  let cb = 0;
  const PASSWORD = "correct horse";
  const s = JSON.parse(JSON.stringify(initial));
  const status = () => ({
    supported: s.supported ?? true,
    unsupported_reason: s.supported === false ? "Screen privacy is available on Windows only." : null,
    password_set: s.password_set,
    credential_error: null,
    selecting: null,
    sessions: s.sessions,
    settings: s.settings,
    shortcut_errors: s.shortcut_errors ?? {},
    retry_after_secs: null,
    notice: null,
    autostart: false,
  });
  window.__emit = (event, payload) => (listeners[event] || []).forEach((id) => window["__cb" + id]?.({ event, payload }));
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: "privacy" }, currentWebview: { label: "privacy" } },
    transformCallback: (fn) => { const id = ++cb; window["__cb" + id] = fn; return id; },
    convertFileSrc: (p) => p,
    invoke: async (cmd, args) => {
      calls.push({ cmd, args });
      switch (cmd) {
        case "plugin:event|listen": (listeners[args.event] ||= []).push(args.handler); return args.handler;
        case "privacy_status": return status();
        case "privacy_auth_get": return s.pending ?? null;
        case "privacy_setup_password": s.password_set = true; return null;
        case "privacy_auth_submit":
          if (args.password !== PASSWORD) throw "Incorrect password.";
          s.sessions = s.sessions.map((x) => (s.pending.target === x.label ? { ...x, state: "unprotected" } : x));
          s.pending = null;
          return null;
        case "privacy_auth_cancel": s.pending = null; return null;
        case "privacy_unlock": {
          const t = s.sessions.find((x) => x.id === args.id);
          s.pending = { token: 5, action: "Unlock this protected area", target: t ? t.label : null, retry_after_secs: null };
          return null;
        }
        case "privacy_save_settings": return !(s.settings.auto_lock.after_secs !== null && args.settings.auto_lock.after_secs === null);
        default: return null;
      }
    },
  };
}

const session = (id, label, state, extra = {}) => ({
  id, kind: "window", label, detail: "EXCEL.EXE", state, render: "blur", effective_render: "blur", note: null, created_at_ms: 1, from_rule: false, ...extra,
});
const settings = {
  render: "blur", blur_strength: 6, blackout_color: "#16161c",
  shortcuts: { protect_window: "Ctrl+Alt+B", protect_region: "Ctrl+Alt+R", lock_all: "Ctrl+Alt+L", unlock: "Ctrl+Alt+U" },
  auto_lock: { after_secs: 60, basis: "app_inactive" },
  rules: [],
};

(async () => {
  await new Promise((r) => server.listen(0, r));
  const url = `http://127.0.0.1:${server.address().port}/`;
  const browser = await chromium.launch();
  const errors = [];
  const open = async (state) => {
    const page = await browser.newPage();
    page.on("pageerror", (e) => errors.push(e.message));
    await page.addInitScript(mockTauri, state);
    await page.goto(url);
    await page.waitForSelector(".pv-card .pv-header");
    return page;
  };
  const callsOn = (page, cmd) => page.evaluate((c) => window.__calls.filter((x) => x.cmd === c).map((x) => x.args), cmd);

  // First run: a password must be set before anything can be protected.
  let page = await open({ password_set: false, sessions: [], settings });
  check("setup is shown when no password exists", (await page.locator("#pv-title").textContent()) === "Set up Screen Privacy");
  const [pw, confirm] = [page.locator('input[autocomplete="new-password"]').nth(0), page.locator('input[autocomplete="new-password"]').nth(1)];
  check("password fields are masked by default", (await pw.getAttribute("type")) === "password");
  await page.click('button[aria-label="Show password"]');
  check("visibility toggle reveals the password", (await pw.getAttribute("type")) === "text");
  await page.click("text=Set Password");
  check("an empty password is refused", (await page.locator(".snippet-error").textContent()).includes("Enter a password"));
  await pw.fill("short");
  await confirm.fill("short");
  await page.click("text=Set Password");
  check("a short password is refused", (await page.locator(".snippet-error").textContent()).includes("at least 8"));
  await pw.fill("long enough 1");
  await confirm.fill("long enough 2");
  check("mismatched confirmation is refused", (await page.locator(".snippet-error").textContent()).includes("don't match"));
  check("nothing was sent while invalid", (await callsOn(page, "privacy_setup_password")).length === 0);
  await confirm.fill("long enough 1");
  await page.click("text=Set Password");
  await page.waitForSelector(".pv-tabs");
  check("a valid password is saved", JSON.stringify(await callsOn(page, "privacy_setup_password")) === JSON.stringify([{ password: "long enough 1", confirm: "long enough 1" }]));
  check("then the management view opens", (await page.locator("#pv-title").textContent()) === "Screen Privacy");
  await page.close();

  // Management view.
  page = await open({
    password_set: true,
    settings,
    sessions: [session(1, "Budget.xlsx - Excel", "locked"), session(2, "Notes", "unprotected"), session(3, "Region", "locked", { kind: "region", effective_render: "blackout", note: "Screen regions use blackout." })],
  });
  const rows = page.locator('ul[aria-label="Protected areas"] > li');
  check("every protected area is listed", (await rows.count()) === 3);
  check("locked areas offer Unlock…, unlocked ones Lock", (await rows.nth(0).locator("text=Unlock…").count()) === 1 && (await rows.nth(1).locator("button", { hasText: /^Lock$/ }).count()) === 1);
  check("removing a locked area is marked as needing the password", (await rows.nth(0).locator("text=Remove…").count()) === 1);
  check("a blur fallback is explained", (await rows.nth(2).textContent()).includes("Blacked out") && (await rows.nth(2).textContent()).includes("Screen regions use blackout."));
  await rows.nth(1).locator("button", { hasText: /^Lock$/ }).click();
  check("Lock needs no password", JSON.stringify(await callsOn(page, "privacy_lock")) === JSON.stringify([{ id: 2 }]));

  // Unlock: the backend asks for the password; the window turns into the dialog.
  await rows.nth(0).locator("text=Unlock…").click();
  check("Unlock asks the backend for that area only", JSON.stringify(await callsOn(page, "privacy_unlock")) === JSON.stringify([{ id: 1 }]));
  await page.evaluate(() => window.__emit("clipet://privacy-changed"));
  await page.waitForSelector('[role="dialog"]');
  check("the dialog names the area", (await page.locator('[role="dialog"]').textContent()).includes("Budget.xlsx - Excel"));
  const input = page.locator('[role="dialog"] input');
  check("the password field has focus and is masked", (await page.evaluate(() => document.activeElement?.type)) === "password");
  await input.fill("wrong password");
  await page.keyboard.press("Enter");
  await page.waitForSelector('[role="dialog"] .snippet-error');
  check("a wrong password shows an error", (await page.locator('[role="dialog"] .snippet-error').textContent()).includes("Incorrect"));
  check("…clears the field", (await input.inputValue()) === "");
  check("…and keeps the dialog open", (await page.locator('[role="dialog"]').count()) === 1);
  await page.keyboard.press("Escape");
  await page.waitForTimeout(100);
  check("Escape cancels", JSON.stringify(await callsOn(page, "privacy_auth_cancel")) === JSON.stringify([{ token: 5 }]));
  check("…and nothing was unlocked", (await page.locator('ul[aria-label="Protected areas"] > li').nth(0).textContent()).includes("Locked"));

  await page.locator('ul[aria-label="Protected areas"] > li').nth(0).locator("text=Unlock…").click();
  await page.evaluate(() => window.__emit("clipet://privacy-changed"));
  await page.waitForSelector('[role="dialog"]');
  await page.locator('[role="dialog"] input').fill("correct horse");
  await page.keyboard.press("Enter");
  await page.waitForSelector(".pv-tabs");
  check("the right password closes the dialog", (await page.locator('[role="dialog"]').count()) === 0);
  check("…and only that area is unlocked", (await page.locator('ul[aria-label="Protected areas"] > li').nth(0).textContent()).includes("Unlocked") && (await page.locator('ul[aria-label="Protected areas"] > li').nth(2).textContent()).includes("Locked"));

  // Settings: weakening needs the password (the backend decides; the view says so).
  await page.click('button[role="tab"]:has-text("Settings")');
  check("shortcuts show their defaults", (await page.locator(".pv-shortcut").first().inputValue()) === "Ctrl+Alt+B");
  await page.locator('label.hs-row:has-text("Unlocked areas lock") select').selectOption("off");
  await page.click("button:has-text('Save')");
  await page.waitForSelector(".pv-notice");
  check("turning auto-lock off says it needs the password", (await page.locator(".pv-notice").first().textContent()).includes("after you enter your password"));
  const saved = await callsOn(page, "privacy_save_settings");
  check("…and sent the new settings", saved.length === 1 && saved[0].settings.auto_lock.after_secs === null);
  await page.close();

  // Not Windows: says so instead of offering controls that can't work.
  page = await open({ supported: false, password_set: false, sessions: [], settings });
  check("unsupported platforms explain why", (await page.locator(".pv-text").textContent()).includes("Windows only"));
  await page.close();

  check("no JavaScript errors", errors.length === 0, errors.join(" | "));
  await browser.close();
  server.close();
  const failed = results.filter((r) => !r.ok).length;
  console.log(`\n${results.length - failed}/${results.length} passed`);
  process.exit(failed ? 1 : 0);
})();
