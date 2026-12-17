// Render the enbygg brand SVGs (crates/enbygg-ha-api/brand/*.svg) into the PNG/ICO files the
// HA frontend asks for. Needs Chrome and puppeteer-core installed next to this script:
//   (cd scripts && npm i --no-save puppeteer-core) && node scripts/render-brand.mjs
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import puppeteer from "puppeteer-core";

const DIR = join(dirname(fileURLToPath(import.meta.url)), "..", "crates", "enbygg-ha-api", "brand");
const svg = (name) => readFileSync(join(DIR, name), "utf8");
const browser = await puppeteer.launch({
  executablePath: process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  headless: true,
});
const page = await browser.newPage();

async function render(source, out, w, h = w, background = "transparent") {
  await page.setViewport({ width: w, height: h, deviceScaleFactor: 1 });
  const side = Math.min(w, h);
  await page.setContent(
    `<html><body style="margin:0;width:${w}px;height:${h}px;display:flex;align-items:center;justify-content:center;background:${background}">` +
      `<div style="width:${side}px;height:${side}px">${source.replace("<svg ", `<svg width="${side}" height="${side}" `)}</div></body></html>`,
  );
  const png = await page.screenshot({ type: "png", omitBackground: background === "transparent" });
  writeFileSync(join(DIR, out), png);
  return png;
}

const logo = svg("logo.svg");
const full = svg("logo-maskable.svg");
const png16 = await render(logo, "favicon-16x16.png", 16);
const png32 = await render(logo, "favicon-32x32.png", 32);
for (const s of [192, 384, 512, 1024]) await render(logo, `favicon-${s}x${s}.png`, s);
await render(full, "favicon-apple-180x180.png", 180);
for (const s of [48, 72, 96, 128, 192, 384, 512]) await render(full, `maskable_icon-${s}x${s}.png`, s);
for (const [w, h] of [[70, 70], [150, 150], [310, 310], [310, 150]]) {
  await render(logo, `tile-win-${w}x${h}.png`, w, h, "#B7410E");
}
await browser.close();

// favicon.ico with PNG entries (16 and 32).
const entries = [[16, png16], [32, png32]];
const header = Buffer.alloc(6 + 16 * entries.length);
header.writeUInt16LE(0, 0);
header.writeUInt16LE(1, 2);
header.writeUInt16LE(entries.length, 4);
let offset = header.length;
entries.forEach(([size, png], i) => {
  const at = 6 + 16 * i;
  header.writeUInt8(size, at);
  header.writeUInt8(size, at + 1);
  header.writeUInt16LE(1, at + 4);
  header.writeUInt16LE(32, at + 6);
  header.writeUInt32LE(png.length, at + 8);
  header.writeUInt32LE(offset, at + 12);
  offset += png.length;
});
writeFileSync(join(DIR, "favicon.ico"), Buffer.concat([header, ...entries.map(([, p]) => p)]));
console.log("rendered into", DIR);
