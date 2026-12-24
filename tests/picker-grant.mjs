// Picking single files grants only those files. The buttons that pick them, the checks before an
// extract next to the archive, and the "other discs" offer must all still work with just that.
import puppeteer from "/workspace/testenv/node_modules/puppeteer-core/lib/esm/puppeteer/puppeteer-core.js";
import { execFileSync } from "child_process";
import fs from "fs";
import os from "os";
import path from "path";

const PORT = process.env.UNPACK_BRIDGE_PORT || 18790;
const ROOT = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "unpack-picker-grant-")));
const dir = (n) => { const d = path.join(ROOT, n); fs.mkdirSync(d, { recursive: true }); return d; };
const DATA = process.env.TESTDATA || "/workspace/testdata";
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
let fails = 0;
const check = (n, ok, info = "") => { if (!ok) fails++; console.log((ok ? "PASS " : "FAIL ") + n + (info ? " — " + info : "")); };

const pack = dir("pack"), packFolder = dir("pack-folder"), beside = dir("beside"), discs = dir("discs"), other = dir("other");
fs.writeFileSync(pack + "/one.txt", "one");
fs.writeFileSync(packFolder + "/two.txt", "two");
fs.copyFileSync(DATA + "/plain.7z", beside + "/plain.7z");
fs.writeFileSync(discs + "/private.iso", Buffer.alloc(1024));
const mk = (name, media, disc) => execFileSync("python3", [new URL("./make_iso.py", import.meta.url).pathname, discs + "/" + name, "4D5307E6", String(256 * 1024), media, String(disc), "2"]);
mk("Test Game (Disc 1).iso", "11111111", 1);
mk("Test Game (Disc 2).iso", "22222222", 2);

const b = await puppeteer.launch({ executablePath: "/usr/bin/google-chrome", args: ["--no-sandbox"] });
try {
  const p = await b.newPage();
  const errors = [];
  p.on("pageerror", (e) => errors.push(String(e)));
  await p.evaluateOnNewDocument(fs.readFileSync(new URL("./test-shim.js", import.meta.url), "utf8"));
  await p.goto(`http://127.0.0.1:${PORT}/`, { waitUntil: "load" });
  await wait(900);
  const click = (sel) => p.evaluate((s) => { const e = document.querySelector(s); if (!e) throw new Error("missing " + s); e.click(); }, sel);
  const invoke = (cmd, args) => p.evaluate((c, a) => window.__TAURI__.core.invoke(c, a).then((ok) => ({ ok }), (e) => ({ err: String(e) })), cmd, args);
  const rows = (sel) => p.evaluate((s) => [...document.querySelectorAll(s)].map((e) => e.textContent).join(" | "), sel);

  // Create archive: Add files / Add folder
  await p.evaluate((f, d) => { window.__TEST.pick = [f]; window.__TEST.folder = d; }, pack + "/one.txt", packFolder);
  await click("[data-action=create]");
  await click("[data-cmp-add-files]");
  await wait(500);
  await click("[data-cmp-add-folder]");
  await wait(500);
  const items = await rows(".cmp-list");
  check("Create archive: Add files and Add folder take the picks", /one\.txt/.test(items) && /pack-folder/.test(items), items);
  await click("[data-cmp-close]");

  // Extract beside: only the archive is picked, not its folder
  await p.evaluate((f) => { window.__TEST.pick = [f]; }, beside + "/plain.7z");
  await invoke("pick_path", { kind: "files" });
  const pre = await invoke("preflight_local", { dest: beside, paths: [beside + "/plain.7z"], autoIso: "off" });
  check("preflight runs for the folder next to a picked archive", !!pre.ok && Array.isArray(pre.ok.issues), JSON.stringify(pre));
  // A sparse file far bigger than the drive: the page must hear about it, but not be blocked.
  const huge = beside + "/huge.7z";
  fs.closeSync(fs.openSync(huge, "w"));
  try {
    fs.truncateSync(huge, 8 * 2 ** 40);
    await p.evaluate((f) => { window.__TEST.pick = [f]; }, huge);
    await invoke("pick_path", { kind: "files" });
    const big = await invoke("preflight_local", { dest: beside, paths: [huge], autoIso: "off" });
    check("preflight warns when the queue is bigger than the free space", !!big.ok?.ok && big.ok.issues.some((i) => i.level === "warn" && /may not fit/.test(i.text)), JSON.stringify(big));
  } finally { fs.rmSync(huge, { force: true }); }
  check("preflight refuses any other folder", !!(await invoke("preflight_local", { dest: other, paths: [beside + "/plain.7z"] })).err);
  const ext = (dest) => invoke("extract_archive", { id: "pg" + Date.now(), path: beside + "/plain.7z", dest, collision: "number", layout: "folder", skipJunk: true });
  check("extract next to a picked archive works", !!(await ext(beside)).ok);
  check("extract to any other folder is refused", !!(await ext(other)).err && !fs.readdirSync(other).length);

  // ISO panel: Add ISOs, then the disc found next to the picked one
  check("a sibling ISO isn't readable before the pick", !!(await invoke("iso_info", { path: discs + "/Test Game (Disc 1).iso" })).err);
  // The panel opens from any dropped ISO; use one in its own folder.
  const opener = dir("opener") + "/opener.iso";
  fs.writeFileSync(opener, Buffer.alloc(1024));
  await p.evaluate((f) => window.__TEST.drop([f]), opener);
  await p.waitForSelector("[data-god-add]", { timeout: 8000 });
  await p.evaluate((f) => { window.__TEST.pick = [f]; }, discs + "/Test Game (Disc 2).iso");
  await click("[data-god-add]");
  await p.waitForSelector("[data-god-offer-yes]", { timeout: 10000 }).catch(() => {});
  check("Add ISOs takes the pick and offers the other disc", /Disc 1/.test(await rows("[data-god-offer]")), await rows(".god-row .name"));
  if (await p.$("[data-god-offer-yes]")) await click("[data-god-offer-yes]");
  await wait(1200);
  check("the offered disc is added and readable", /Disc 1\)\.iso/.test(await rows(".god-row .name")) && !/Can't convert/.test((await rows(".god-row")).split("Disc 1).iso")[1] || "Can't convert"), await rows(".god-row .qstatus"));
  check("other ISOs in that folder stay closed", !!(await invoke("file_info", { path: discs + "/private.iso" })).err);
  check("no page errors", !errors.length, errors.join("; "));
} finally {
  await b.close();
  fs.rmSync(ROOT, { recursive: true, force: true });
}
if (fails) process.exit(1);
console.log("picker-grant.mjs: all passed");
