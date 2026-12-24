#!/usr/bin/env node
// Repository lints that catch contract regressions unit tests cannot see:
// i18n parity + static key usage, Tauri IPC/event contract, version/release
// consistency, core dependency boundaries, and platform guards that previously
// only failed in a release build. Runs locally and in CI (scripts/ci.sh).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const errors = [];

function fail(msg) {
  errors.push(msg);
}

function read(rel) {
  return fs.readFileSync(path.join(root, rel), "utf8");
}

function walk(dir, exts, out = []) {
  for (const entry of fs.readdirSync(path.join(root, dir), { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === "dist" || entry.name === "target") continue;
    const rel = path.posix.join(dir, entry.name);
    if (entry.isDirectory()) walk(rel, exts, out);
    else if (exts.some((e) => entry.name.endsWith(e))) out.push(rel);
  }
  return out;
}

// ---- 1. i18n parity + static key usage -------------------------------------
const localesRoot = "apps/desktop/src/i18n/locales";
const nsFiles = fs
  .readdirSync(path.join(root, localesRoot, "en"))
  .filter((f) => f.endsWith(".json"))
  .map((f) => f.replace(/\.json$/, ""))
  .sort();
const ptFiles = fs
  .readdirSync(path.join(root, localesRoot, "pt-BR"))
  .filter((f) => f.endsWith(".json"))
  .map((f) => f.replace(/\.json$/, ""))
  .sort();
if (JSON.stringify(nsFiles) !== JSON.stringify(ptFiles)) {
  fail(`i18n namespaces differ between en and pt-BR: ${nsFiles} vs ${ptFiles}`);
}

const catalogs = { en: {}, "pt-BR": {} };
const valueText = (value) => (Array.isArray(value) ? value.join(" ").trim() : String(value).trim());
const placeholders = (value) =>
  [...valueText(value).matchAll(/\{\{\s*([A-Za-z0-9_]+)\s*\}\}/g)].map((m) => m[1]).sort().join(",");

for (const locale of ["en", "pt-BR"]) {
  for (const ns of nsFiles) {
    const file = `${localesRoot}/${locale}/${ns}.json`;
    try {
      catalogs[locale][ns] = JSON.parse(read(file));
    } catch (err) {
      fail(`invalid JSON in ${file}: ${err.message}`);
      catalogs[locale][ns] = {};
    }
  }
}

for (const ns of nsFiles) {
  const en = catalogs.en[ns] ?? {};
  const pt = catalogs["pt-BR"][ns] ?? {};
  const enKeys = Object.keys(en).sort();
  const ptKeys = Object.keys(pt).sort();
  for (const key of enKeys) {
    if (!(key in pt)) fail(`i18n ${ns}: missing pt-BR key "${key}"`);
    else if (placeholders(en[key]) !== placeholders(pt[key])) {
      fail(
        `i18n ${ns}.${key}: interpolation differs (en={{${placeholders(en[key])}}} pt-BR={{${placeholders(pt[key])}}})`,
      );
    }
    if (!valueText(en[key])) fail(`i18n ${ns}.${key}: empty en value`);
  }
  for (const key of ptKeys) {
    if (!(key in en)) fail(`i18n ${ns}: missing en key "${key}"`);
    if (!valueText(pt[key])) fail(`i18n ${ns}.${key}: empty pt-BR value`);
  }
}

function extractNamespaces(source) {
  const namespaces = new Set();
  const callRe = /useTranslation\(\s*(\[[^\]]*\]|"[^"]+"|'[^']+')\s*\)/g;
  for (const m of source.matchAll(callRe)) {
    for (const q of m[1].matchAll(/["']([^"']+)["']/g)) namespaces.add(q[1]);
  }
  return [...namespaces];
}

for (const file of walk("apps/desktop/src", [".ts", ".tsx"])) {
  const source = read(file);
  const namespaces = extractNamespaces(source);
  if (namespaces.length === 0) continue;
  const defaultNs = namespaces.includes("common") ? "common" : namespaces[namespaces.length - 1];
  for (const m of source.matchAll(/\bt\(\s*["']([^"']+)["']/g)) {
    const raw = m[1];
    let ns = defaultNs;
    let key = raw;
    if (raw.includes(":")) [ns, key] = raw.split(":", 2);
    if (!catalogs.en[ns]) {
      fail(`${file}: t("${raw}") uses unknown namespace "${ns}"`);
      continue;
    }
    if (!(key in catalogs.en[ns])) fail(`${file}: t("${raw}") missing from en/${ns}.json`);
    if (!(key in catalogs["pt-BR"][ns])) fail(`${file}: t("${raw}") missing from pt-BR/${ns}.json`);
  }
}

// ---- 2. Tauri IPC + event contract -----------------------------------------
const libRs = read("apps/desktop/src-tauri/src/lib.rs");
const handlerMatch = libRs.match(/generate_handler!\[([\s\S]*?)\]/);
if (!handlerMatch) fail("lib.rs: generate_handler![] not found");
const rustCommands = new Set(
  (handlerMatch?.[1] ?? "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean),
);
const tauriTs = read("apps/desktop/src/lib/tauri.ts");
const tsCommands = new Set(
  [...tauriTs.matchAll(/invoke(?:<[^>]*>)?\(\s*["']([^"']+)["']/g)].map((m) => m[1]),
);
for (const name of rustCommands) {
  if (!tsCommands.has(name)) fail(`IPC: command "${name}" registered in Rust but not invoked from tauri.ts`);
}
for (const name of tsCommands) {
  if (!rustCommands.has(name)) fail(`IPC: command "${name}" invoked from tauri.ts but not registered in lib.rs`);
}

const rustEvents = new Set([...libRs.matchAll(/\.emit\(\s*["']([^"']+)["']/g)].map((m) => m[1]));
const tsEvents = new Set([...tauriTs.matchAll(/listen(?:<[^>]*>)?\(\s*["']([^"']+)["']/g)].map((m) => m[1]));
for (const name of rustEvents) {
  if (!tsEvents.has(name)) fail(`IPC: event "${name}" emitted in Rust but not listened to in tauri.ts`);
}
for (const name of tsEvents) {
  if (!rustEvents.has(name)) fail(`IPC: event "${name}" listened in tauri.ts but never emitted in lib.rs`);
}

// ---- 3. Version / release consistency --------------------------------------
const cargoToml = read("Cargo.toml");
const workspaceVersion = cargoToml.match(/^\[workspace\.package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
const pkg = JSON.parse(read("apps/desktop/package.json"));
const tauriConf = JSON.parse(read("apps/desktop/src-tauri/tauri.conf.json"));
const lock = read("Cargo.lock");
const lockVersions = [...lock.matchAll(/\[\[package\]\]\nname = "(wren(?:-[a-z]+)?)"\nversion = "([^"]+)"/g)];
if (!workspaceVersion) fail("Cargo.toml: workspace.package.version not found");
for (const [label, value] of [
  ["package.json", pkg.version],
  ["tauri.conf.json", tauriConf.version],
  ...lockVersions.map((m) => [`Cargo.lock ${m[1]}`, m[2]]),
]) {
  if (value !== workspaceVersion) fail(`version mismatch: ${label} is ${value}, workspace is ${workspaceVersion}`);
}
const changelog = read("CHANGELOG.md");
if (workspaceVersion && !changelog.includes(`## [${workspaceVersion}]`)) {
  fail(`CHANGELOG.md has no "## [${workspaceVersion}]" section`);
}

// macOS deployment target: Tauri overrides MACOSX_DEPLOYMENT_TARGET from this
// field, and transcribe-cpp's C++ needs std::filesystem (10.15+). A release
// without it fails only on the macOS release job.
const minMac = tauriConf.bundle?.macOS?.minimumSystemVersion;
if (!minMac) fail("tauri.conf.json: bundle.macOS.minimumSystemVersion is missing");
else {
  const [maj, min] = minMac.split(".").map(Number);
  if (!(maj > 10 || (maj === 10 && min >= 15))) {
    fail(`tauri.conf.json: macOS minimumSystemVersion ${minMac} is below 10.15`);
  }
}

// ---- 4. wren-core dependency boundary --------------------------------------
const coreManifest = read("crates/wren-core/Cargo.toml");
const depsBlock = coreManifest.match(/^\[dependencies\]([\s\S]*?)(?=^\[|$)/m)?.[1] ?? "";
for (const forbidden of ["wren-adapters", "wren-embedded", "tauri", "wgpu", "reqwest", "cpal"]) {
  if (new RegExp(`^${forbidden}\\b|\\b${forbidden}\\s*=`, "m").test(depsBlock)) {
    fail(`wren-core: forbidden runtime dependency "${forbidden}" in [dependencies]`);
  }
}
for (const file of walk("crates/wren-core/src", [".rs"])) {
  const source = read(file);
  for (const token of ["std::fs", "std::net", "std::process", "tauri::", "reqwest::"]) {
    // Ignore comments so docs explaining "the core never uses std::fs" pass.
    const code = source
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .replace(/^\s*\/\/.*$/gm, "");
    if (code.includes(token)) fail(`${file}: wren-core must stay I/O-free (found ${token})`);
  }
}

// ---- 5. Previous field regressions: platform guards ------------------------
const mainRs = read("apps/desktop/src-tauri/src/main.rs");
if (!/prepare_linux_webkit_env\(\);\s*\n\s*wren_lib::run\(\);/.test(mainRs)) {
  fail("main.rs: prepare_linux_webkit_env() must run before wren_lib::run()");
}
if (!mainRs.includes("WEBKIT_DISABLE_DMABUF_RENDERER")) {
  fail("main.rs: missing WebKit DMA-BUF workaround");
}
const overlayRs = read("apps/desktop/src-tauri/src/overlay_native.rs");
if (!/is_software_device\(/.test(overlayRs)) {
  fail("overlay_native.rs: software GPU adapter rejection guard is missing");
}
if (!/rejected software adapter/.test(overlayRs)) {
  fail("overlay_native.rs: rejected software adapter must be logged");
}

if (errors.length > 0) {
  console.error(`lint: ${errors.length} problem(s) found\n`);
  for (const e of errors) console.error(`  - ${e}`);
  process.exit(1);
}
console.log(
  `lint: ok (${nsFiles.length} i18n namespaces, ${rustCommands.size} IPC commands, ${rustEvents.size} events, version ${workspaceVersion})`,
);
