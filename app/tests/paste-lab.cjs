// Headless evidence for the paste-formatting investigation (see
// tests/paste-lab/index.html). Never touches the real system clipboard: each
// payload is delivered as a synthetic paste event (what a page sees) and, for
// the browser's own rich paste, through `insertHTML` (the same
// ReplaceSelectionCommand path Chrome uses to insert pasted HTML).
//
//   node tests/paste-lab.cjs
const path = require("path");
const { chromium } = require("playwright");

const PAGE = "file://" + path.join(__dirname, "paste-lab", "index.html");

(async () => {
  const browser = await chromium.launch();
  const page = await browser.newPage();
  await page.goto(PAGE);
  let failures = 0;
  const check = (label, ok, detail) => {
    console.log(`${ok ? "PASS" : "FAIL"}  ${label}${detail ? "  — " + detail : ""}`);
    if (!ok) failures++;
  };

  const results = await page.evaluate(() => {
    const { FIXTURES, analyzePaste, sanitize, plainToHtml } = window.__pasteLab;
    const native = document.querySelector('[data-chat="main"] [data-kind="native-rich"]');
    const lines = el => el.innerText.split("\n").filter(l => l.trim()).length;
    const colorOfFirstText = el => {
      const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
      const node = walker.nextNode();
      return node ? getComputedStyle(node.parentElement).color : null;
    };
    const out = {};
    for (const [name, f] of Object.entries(FIXTURES)) {
      const dt = new DataTransfer();
      dt.setData("text/plain", f.text);
      if (f.html) dt.setData("text/html", f.html);
      const a = analyzePaste(dt);
      const expectedLines = f.text.split(/\r\n|\n/).filter(l => l.trim()).length;
      const run = html => {
        native.innerHTML = "";
        native.focus();
        document.execCommand("insertHTML", false, html);
        return { lines: lines(native), color: colorOfFirstText(native) };
      };
      const probe = document.createElement("div");
      document.body.appendChild(probe);
      const renderLines = html => { probe.innerHTML = html; const n = lines(probe); return n; };
      out[name] = {
        flags: a.flags.map(x => x.label),
        styleOnly: a.analysis ? a.analysis.styleOnly : null,
        expectedLines,
        nativeWithHtml: f.html ? run(f.html) : null,
        nativePlain: run(plainToHtml(f.text)),
        sanitizedSimpleLines: f.html ? renderLines(sanitize(f.html, false)) : null,
        sanitizedPreLines: f.html ? renderLines(sanitize(f.html, true)) : null,
        plainLines: renderLines(plainToHtml(f.text)),
      };
      probe.remove();
    }
    return out;
  });

  const v = results.vscode;
  console.log("\nVS Code / Claude Code-shaped payload:", JSON.stringify(v, null, 1));
  check("inspector flags the VS Code HTML as a style-only wrapper", v.styleOnly === true);
  check("inspector flags transparent text", v.flags.some(f => /transparent/.test(f)));
  check(
    "Chrome's own rich insert of that HTML keeps the transparent text colour (invisible text)",
    v.nativeWithHtml.color === "rgba(0, 0, 0, 0)",
    `computed color ${v.nativeWithHtml.color}`
  );
  check(
    "a sanitizer that drops styles collapses all lines into one",
    v.sanitizedSimpleLines === 1,
    `${v.sanitizedSimpleLines} line(s) vs ${v.expectedLines} expected`
  );
  check(
    "the same content as plain text keeps every line",
    v.plainLines === v.expectedLines && v.nativePlain.lines === v.expectedLines,
    `${v.plainLines}/${v.expectedLines}`
  );
  const s = results.structured;
  console.log("\nStructured HTML payload:", JSON.stringify(s, null, 1));
  check("structured HTML is recognised as real structure", s.styleOnly === false);
  check("structured HTML keeps its structure through a style-dropping sanitizer", s.sanitizedSimpleLines >= 8, `${s.sanitizedSimpleLines} lines`);

  await browser.close();
  console.log(failures ? `\n${failures} check(s) failed` : "\nall checks passed");
  process.exit(failures ? 1 : 0);
})();
