import { execFileSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { SIZE_BAR } from "./check-package.mjs";

const MODULES = [["default", "wasm"], ["H.264", "wasm-h264"]];
const count = value => value.toLocaleString("en-US");

export function parseRecord(text) {
  try {
    const record = JSON.parse(text);
    const sizes = MODULES.map(([name]) => record.gzipBytes[name]);
    return /^[0-9a-f]{40}$/.test(record.commit) && sizes.every(size => Number.isSafeInteger(size) && size > 0) ? record : null;
  } catch {
    return null;
  }
}

export function sizeChange(sizes, main) {
  const lines = MODULES.map(([name]) => {
    const size = sizes[name];
    const room = size <= SIZE_BAR ? `${count(SIZE_BAR - size)} below the limit` : `${count(size - SIZE_BAR)} above the limit`;
    if (!main) return `${name} module: ${count(size)} bytes with gzip -9, ${room}`;
    const change = size - main.gzipBytes[name];
    const against = change === 0 ? "as on main" : `${count(Math.abs(change))} ${change > 0 ? "more" : "fewer"} than main's ${count(main.gzipBytes[name])}`;
    return `${name} module: ${count(size)} bytes with gzip -9, ${against}, ${room}`;
  });
  return [...lines, main ? `main's sizes are from commit ${main.commit}` : "main's sizes could not be read, so there is no comparison"];
}

function main([file, option]) {
  const sizes = Object.fromEntries(MODULES.map(([name, directory]) => {
    const wasm = readFileSync(new URL(`../../${directory}/wasm/coreav_bg.wasm`, import.meta.url));
    return [name, execFileSync("gzip", ["-9", "-n", "-c"], { input: wasm, maxBuffer: 64 * 1024 * 1024 }).length];
  }));
  let text = "";
  try { text = readFileSync(file, "utf8"); } catch {}
  const lines = sizeChange(sizes, parseRecord(text));
  console.log(lines.join("\n"));
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `\n### WebAssembly module sizes\n\n${lines.map(line => `- ${line}\n`).join("")}`);
  if (option === "--record") {
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, JSON.stringify({ commit: process.env.GITHUB_SHA, gzipBytes: sizes }));
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main(process.argv.slice(2));
