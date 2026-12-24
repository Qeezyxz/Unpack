// Files opened from Explorer (right-click / double-click) must work from a folder Unpack has never
// been given. Nothing here calls __test_grant or drops anything first: that would hide the bug.
import puppeteer from "/workspace/testenv/node_modules/puppeteer-core/lib/esm/puppeteer/puppeteer-core.js";
import fs from "fs";
import os from "os";
import path from "path";

const OUT = path.join(os.tmpdir(), `unpack-launch-grant-${process.pid}-${Date.now()}`);
const D = process.env.TESTDATA || "/workspace/testdata";
const URL_ = `http://127.0.0.1:${process.env.UNPACK_BRIDGE_PORT || 18790}/`;
const folder = (name) => {
  const d = path.join(OUT, name);
  fs.mkdirSync(d, { recursive: true });
  fs.copyFileSync(D + "/plain.zip", path.join(d, "plain.zip"));
  return d;
};

let fails = 0;
const check = (name, ok, info = "") => { if (!ok) fails++; console.log((ok ? "PASS " : "FAIL ") + name + (info ? " — " + info : "")); };
const b = await puppeteer.launch({ executablePath: "/usr/bin/google-chrome", args: ["--no-sandbox"], protocolTimeout: 60000 });
const p = await b.newPage();
await p.evaluateOnNewDocument(fs.readFileSync(new URL("./test-shim.js", import.meta.url), "utf8"));
await p.goto(URL_, { waitUntil: "load" });
await new Promise((r) => setTimeout(r, 800));

const call = (cmd, args) => p.evaluate((c, a) => window.__TAURI__.core.invoke(c, a).then(() => true, () => false), cmd, args);
const push = (...args) => call("__push_launch", { args });
const until = async (fn, ms = 10000) => { for (const end = Date.now() + ms; Date.now() < end;) { if (await fn()) return true; await new Promise((r) => setTimeout(r, 100)); } return false; };
const toast = () => p.evaluate(() => document.querySelector(".toast")?.textContent || "");

const here = folder("here");
check("a folder is refused before anything is opened from it", !(await call("file_info", { path: here + "/plain.zip" })));
await push("--extract-here", here + "/plain.zip");
check("right-click: extract here from a new folder", await until(() => fs.existsSync(here + "/a.txt")), fs.readdirSync(here).join() + " " + (await toast()));

const sub = folder("folder");
await push("--extract-folder", sub + "/plain.zip");
check("right-click: extract to folder from a new folder", await until(() => fs.existsSync(sub + "/plain/a.txt")), fs.readdirSync(sub).join());

const open = folder("open");
await p.evaluate(() => document.querySelector("[data-action=clear-all]")?.click());
await push(open + "/plain.zip");
check("double-click opens the archive from a new folder", await until(() => p.evaluate(() => document.querySelector(".panel h2")?.textContent === "plain.zip" && /files ·/.test(document.querySelector(".status-line")?.textContent || ""))));
check("double-click doesn't extract", fs.readdirSync(open).join() === "plain.zip", fs.readdirSync(open).join());

const never = folder("never");
check("a folder nothing was opened from stays refused", !(await call("file_info", { path: never + "/plain.zip" })));
await push("/etc/hosts");
check("a file in a system folder is refused with a message", await until(async () => /system location/i.test(await toast())), await toast());
check("and stays refused", !(await call("file_info", { path: "/etc/hosts" })));

await b.close();
fs.rmSync(OUT, { recursive: true, force: true });
if (fails) process.exit(1);
console.log("all passed");
