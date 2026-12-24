// UI tests for how windows behave: focus, Escape, Tab, stacking, scroll, clicks and layout.
import puppeteer from "/workspace/testenv/node_modules/puppeteer-core/lib/esm/puppeteer/puppeteer-core.js";
import fs from "fs";

let fails = 0;
const check = (name, ok, extra = "") => { console.log(`${ok ? "PASS" : "FAIL"} ${name}${ok ? "" : " " + extra}`); if (!ok) fails++; };
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const DIR = "/tmp/unpack-windows-e2e";
fs.rmSync(DIR, { recursive: true, force: true });
fs.mkdirSync(DIR, { recursive: true });
fs.writeFileSync(DIR + "/plugin.bin", "x");

// The FTP password field makes desktop Chrome offer to save it, and that bubble takes the keyboard.
const b = await puppeteer.launch({ executablePath: "/usr/bin/google-chrome", args: ["--no-sandbox"] });
const p = await (await b.createBrowserContext()).newPage(); // private window: no such offer
p.on("pageerror", (e) => check("no page errors", false, e.message));
await p.setViewport({ width: 1180, height: 820 });
await p.evaluateOnNewDocument(fs.readFileSync(new URL("./test-shim.js", import.meta.url), "utf8"));
await p.goto(`http://127.0.0.1:${process.env.UNPACK_BRIDGE_PORT || 18790}/`, { waitUntil: "load" });
await wait(800);

const has = (s) => p.evaluate((q) => !!document.querySelector(q), s);
const focusIn = (s) => p.evaluate((q) => !!document.activeElement?.closest(q), s);
const open = async (action, sel) => { await p.click(`[data-action=${action}]`); await p.waitForSelector(sel, { timeout: 5000 }); await wait(100); };
const key = async (k, ...mods) => { for (const m of mods) await p.keyboard.down(m); await p.keyboard.press(k); for (const m of mods) await p.keyboard.up(m); await wait(250); };

// Every window: named dialog, focus moves in, Escape closes it, focus goes back.
for (const [action, sel] of [["create", "[data-composer]"], ["library", "[data-library]"], ["mods", "[data-mods]"], ["homebrew", "[data-homebrew]"], ["xbox", "[data-xbox]"], ["god", "[data-god]"], ["settings", "[data-settings]"]]) {
  await open(action, sel);
  const d = await p.evaluate((s) => { const e = document.querySelector(s); return { role: e.getAttribute("role"), name: document.getElementById(e.getAttribute("aria-labelledby"))?.textContent.trim(), top: (e.querySelector(".dlg-body") || e).scrollTop, focus: e.contains(document.activeElement), page: document.querySelector(".main").inert }; }, sel);
  check(`${action}: named dialog, focus inside, opens at the top, page behind is inert`, d.role === "dialog" && d.name && d.focus && d.top === 0 && d.page, JSON.stringify(d));
  await key("Escape");
  check(`${action}: Escape closes it and focus goes back to its button`, !(await has(sel)) && (await focusIn(`[data-action=${action}]`)));
}

// Tab never leaves the front window.
await open("homebrew", "[data-homebrew]");
let escaped = false;
for (let i = 0; i < 40; i++) { await p.keyboard.press("Tab"); if (!(await p.evaluate(() => document.activeElement === document.body || !!document.activeElement.closest("[data-homebrew]")))) escaped = true; }
check("Tab stays in the front window", !escaped);
await key("Escape");

// Stacking: the window opened last is in front, and Escape closes only that one.
await open("library", "[data-library]");
await key(",", "Control");
check("Settings opened over the Library is in front", await p.evaluate(() => !!document.elementFromPoint(590, 400)?.closest("[data-settings]")));
await key("Escape");
check("Escape closes only the front window", !(await has("[data-settings]")) && (await has("[data-library]")));
await key("Escape");

// A redraw keeps scroll, focus and doesn't replay the entrance.
await open("settings", "[data-settings]");
await p.evaluate(() => { document.querySelector("[data-settings] .dlg-body").scrollTop = 150; });
await p.click("[data-auto-iso=god]"); await wait(100);
check("redraw keeps scroll and focus", await p.evaluate(() => document.querySelector("[data-settings] .dlg-body").scrollTop > 0 && document.activeElement?.dataset.autoIso === "god" && !!document.querySelector("[data-settings-overlay].settled")));
await p.click("[data-auto-iso=off]");
await key("Escape");

// Send to Xbox: a click right after editing a field counts; coming back from the Library keeps the queue.
await open("xbox", "[data-xbox]");
const widths = await p.evaluate(() => [...document.querySelectorAll(".xb-con input:not([type=checkbox])")].map((e) => Math.round(e.getBoundingClientRect().width)));
check("connection fields are short fields, not full rows", widths.length === 5 && widths.every((w) => w < 220), widths.join());
await p.evaluate((f) => { window.__TEST.pick = [f]; }, DIR + "/plugin.bin");
await p.click("[data-xb-files]"); await p.waitForSelector("[data-xb-item]"); await wait(300);
await p.select("[data-xb-kind]", "dlc"); await wait(300);
await p.click("[data-xb-tid]"); await p.keyboard.type("4d5307e6");
await p.click("[data-xb-lib]"); await p.waitForSelector("[data-library]", { timeout: 3000 }).catch(() => {});
check("one click is enough after editing a field", await has("[data-library]"));
await key("Escape");
check("closing the Library returns to Send to Xbox with its queue", (await has("[data-xb-item]")) && (await p.$eval("[data-xb-tid]", (e) => e.value)) === "4D5307E6");
await key("Escape");

// Download from link: what you typed survives switching tabs.
await open("mods", "[data-mods]");
await p.click("[data-mods-tab=download]"); await p.type("[data-dl-notes]", "my note");
await p.click("[data-mods-tab=names]"); await p.click("[data-mods-tab=download]");
check("download form keeps its text", (await p.$eval("[data-dl-notes]", (e) => e.value)) === "my note");
await key("Escape");

// Smallest window the app allows: nothing sticks out sideways and Done is reachable.
await p.setViewport({ width: 720, height: 520 });
for (const [action, sel, done] of [["library", "[data-library]", "[data-lib-close]"], ["mods", "[data-mods]", "[data-mods-close]"], ["xbox", "[data-xbox]", "[data-xb-close]"], ["settings", "[data-settings]", "[data-settings-close]"]]) {
  await open(action, sel); await wait(400);
  const r = await p.evaluate((s, d) => { const e = document.querySelector(s), x = document.querySelector(d).getBoundingClientRect(); return { side: e.querySelector(".dlg-body").scrollWidth - e.querySelector(".dlg-body").clientWidth, page: document.documentElement.scrollWidth - innerWidth, done: x.top >= 0 && x.bottom <= innerHeight }; }, sel, done);
  check(`720x520 ${action}: fits, Done in view`, r.side <= 0 && r.page <= 0 && r.done, JSON.stringify(r));
  await key("Escape");
}
await b.close();
console.log(fails ? `${fails} FAILED` : "all passed");
process.exit(fails ? 1 : 0);
