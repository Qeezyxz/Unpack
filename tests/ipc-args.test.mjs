// Every invoke("cmd", {...}) in the page must send the arguments the Rust command declares.
// The UI suites run against examples/bridge.rs, which reads JSON loosely, so a wrong shape there
// passes while the real app answers "missing required key". This compares both sides as text.
import fs from "fs";
const root = new URL("..", import.meta.url).pathname;
const rust = fs.readFileSync(root + "src-tauri/src/lib.rs", "utf8");

function splitTop(s, open = "<([{", close = ">)]}") {
  const out = [];
  let depth = 0, cur = "";
  for (const c of s) {
    if (open.includes(c)) depth++;
    if (close.includes(c)) depth--;
    if (c === "," && depth === 0) { out.push(cur); cur = ""; } else cur += c;
  }
  return [...out, cur].map((x) => x.trim()).filter(Boolean);
}
function balanced(s, open) {
  const close = { "(": ")", "{": "}" }[s[open]];
  let d = 0;
  for (let i = open; i < s.length; i++) {
    if (s[i] === s[open]) d++;
    if (s[i] === close && --d === 0) return s.slice(open + 1, i);
  }
  throw new Error("unbalanced");
}

const cmds = {};
for (const m of rust.matchAll(/#\[tauri::command\]\s*(?:#\[[^\]]*\]\s*)*(?:pub )?(?:async )?fn (\w+)\s*\(/g)) {
  cmds[m[1]] = splitTop(balanced(rust, m.index + m[0].length - 1))
    .map((p) => p.match(/^(\w+)\s*:\s*([\s\S]+)$/))
    .filter((p) => p && !/^(tauri::)?(State|AppHandle|Window|WebviewWindow|Webview)\b/.test(p[2]))
    .map((p) => ({ name: p[1].replace(/_(\w)/g, (_, c) => c.toUpperCase()), optional: p[2].startsWith("Option") }));
}

const SPREADS = { "...xboxCon()": ["host", "port", "user", "pass"] };
const bad = [];
let checked = 0;
for (const file of ["src/app.js", "src/native.js"]) {
  const js = fs.readFileSync(root + file, "utf8");
  for (const m of js.matchAll(/invoke\(\s*"(\w+)"\s*(,?)\s*(\{?)/g)) {
    const at = `${file}:${js.slice(0, m.index).split("\n").length} ${m[1]}`;
    if (!cmds[m[1]]) { bad.push(`${at}: no such command`); continue; }
    if (m[2] && !m[3]) continue; // arguments built elsewhere
    const parts = m[3] ? splitTop(balanced(js, m.index + m[0].length - 1), "([{", ")]}") : [];
    const keys = new Set();
    let unknown = false;
    for (const p of parts) {
      if (p.startsWith("...")) SPREADS[p] ? SPREADS[p].forEach((k) => keys.add(k)) : (unknown = true);
      else keys.add(p.match(/^"?(\w+)/)?.[1]);
    }
    checked++;
    const known = cmds[m[1]].map((a) => a.name);
    const missing = cmds[m[1]].filter((a) => !a.optional && !keys.has(a.name)).map((a) => a.name);
    const extra = [...keys].filter((k) => !known.includes(k));
    if (missing.length && !unknown) bad.push(`${at}: missing ${missing.join(", ")}`);
    if (extra.length) bad.push(`${at}: Rust has no argument ${extra.join(", ")}`);
  }
}
for (const b of bad) console.log("FAIL " + b);
if (Object.keys(cmds).length < 50 || checked < 40) bad.push("parsed too little") && console.log("FAIL parsed too little", Object.keys(cmds).length, checked);
if (bad.length) process.exit(1);
console.log(`PASS ${checked} calls match ${Object.keys(cmds).length} commands`);
