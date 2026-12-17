// Load the official HA frontend against enbygg in headless Chrome: log in through the real
// login page, screenshot the dashboard, toggle a light from the UI, and report failed WS commands.
import puppeteer from "puppeteer-core";

const BASE = process.argv[2] ?? "http://127.0.0.1:18123";
const OUT = process.argv[3] ?? ".";
const browser = await puppeteer.launch({
  executablePath: process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  headless: true,
  args: ["--no-first-run", "--window-size=1280,900"],
});
const page = await browser.newPage();
await page.setViewport({ width: 1280, height: 900 });

const failures = [];
const consoleErrors = [];
page.on("console", (m) => { if (m.type() === "error") consoleErrors.push(m.text()); });
const cdp = await page.createCDPSession();
await cdp.send("Network.enable");
const sent = new Map();
cdp.on("Network.webSocketFrameSent", (e) => {
  try { const m = JSON.parse(e.response.payloadData); if (m.id) sent.set(m.id, m.type); } catch {}
});
cdp.on("Network.webSocketFrameReceived", (e) => {
  try {
    const d = JSON.parse(e.response.payloadData);
    for (const m of Array.isArray(d) ? d : [d]) {
      if (m.type === "result" && !m.success) failures.push(`${sent.get(m.id)} → ${m.error?.code}`);
    }
  } catch {}
});

await page.goto(`${BASE}/`, { waitUntil: "networkidle2" });
// The real login page: fill username and password inside its shadow DOM.
await page.waitForFunction(() => location.pathname.startsWith("/auth/authorize"), { timeout: 15000 });
await new Promise((r) => setTimeout(r, 1500));
const typeInto = async (name, value) => {
  const handle = await page.evaluateHandle((n) => {
    const find = (root) => {
      for (const el of root.querySelectorAll("*")) {
        if (el.tagName === "INPUT" && (el.name === n || el.autocomplete === (n === "username" ? "username" : "current-password"))) return el;
        if (el.shadowRoot) { const f = find(el.shadowRoot); if (f) return f; }
      }
      return null;
    };
    return find(document);
  }, name);
  const el = handle.asElement();
  if (!el) throw new Error(`no ${name} field`);
  await el.click();
  await el.type(value);
};
await typeInto("username", "admin");
await typeInto("password", process.env.ENBYGG_ADMIN_PASSWORD ?? "devpass");
await page.keyboard.press("Enter");
await page.waitForFunction(() => !location.pathname.startsWith("/auth"), { timeout: 15000 });
await page.waitForFunction(() => location.pathname.startsWith("/lovelace") || location.pathname.startsWith("/home"), { timeout: 10000 }).catch(() => console.log("not on a dashboard yet"));
await new Promise((r) => setTimeout(r, 4000));
await page.screenshot({ path: `${OUT}/dashboard.png` });
console.log("url:", page.url());

await page.goto(`${BASE}/light`, { waitUntil: "networkidle2" });
await new Promise((r) => setTimeout(r, 3000));
await page.screenshot({ path: `${OUT}/lights.png` });
await page.mouse.click(558, 142);  // the Hallway tile's icon toggles it
await new Promise((r) => setTimeout(r, 1500));
await page.screenshot({ path: `${OUT}/lights-toggled.png` });
// Text the dashboard renders (walk shadow roots).
const text = await page.evaluate(() => {
  const out = [];
  const walk = (root) => {
    for (const el of root.querySelectorAll("*")) {
      if (el.shadowRoot) walk(el.shadowRoot);
      for (const n of el.childNodes) if (n.nodeType === 3 && n.textContent.trim()) out.push(n.textContent.trim());
    }
  };
  walk(document);
  return out.join(" | ");
});
for (const name of ["Kitchen Ceiling", "Living Room Lamp", "Coffee Maker", "Outdoor Temperature", "Front Door"]) {
  console.log(text.includes(name) ? "ok:" : "MISSING:", name);
}
console.log("failed WS commands:", failures.length ? [...new Set(failures)].join(", ") : "none");
console.log("console errors:", consoleErrors.length ? consoleErrors.slice(0, 8).join("\n  ") : "none");
await browser.close();
