#!/usr/bin/env node
// Контракт `tools/list`: сервер обязан отдать ровно реестр из tools.json, у
// каждого инструмента — description и inputSchema. Демон не нужен: tools/list
// ничего не запрашивает. Запускается после сборки, в CI.
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const registry = JSON.parse(readFileSync(join(root, "tools.json"), "utf8"));
const surface = (process.env.SLSKRD_MCP_SURFACE ?? "all").toLowerCase();
const allowDestructive = (process.env.SLSKRD_MCP_ALLOW_DESTRUCTIVE ?? "1") !== "0";
// Ожидаемый набор по режиму: core-ядро или весь реестр, минус разрушающие.
const declared = surface === "core"
  ? registry.core
  : allowDestructive
    ? registry.tools
    : registry.tools.filter((name) => !registry.destructive.includes(name));

const child = spawn(process.execPath, [join(root, "dist", "index.js")], {
  stdio: ["pipe", "pipe", "inherit"],
  env: { ...process.env, SLSKRD_URL: "http://127.0.0.1:1" },
});

let buffer = "";
const timer = setTimeout(() => {
  console.error("tools/list contract: timeout");
  child.kill();
  process.exit(1);
}, 15_000);

child.stdout.on("data", (chunk) => {
  buffer += chunk.toString();
  for (const line of buffer.split("\n")) {
    if (!line.startsWith("{")) continue;
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      continue;
    }
    if (message.id !== 2) continue;
    clearTimeout(timer);
    child.kill();
    const tools = message.result?.tools ?? [];
    const names = tools.map((tool) => tool.name);
    const missing = declared.filter((name) => !names.includes(name));
    const extra = names.filter((name) => !declared.includes(name));
    const thin = tools
      .filter((tool) => !tool.description || typeof tool.inputSchema !== "object")
      .map((tool) => tool.name);
    if (missing.length || extra.length || thin.length) {
      console.error("tools/list contract failed");
      if (missing.length) console.error("  missing:", missing.join(", "));
      if (extra.length) console.error("  not in registry:", extra.join(", "));
      if (thin.length) console.error("  no description/inputSchema:", thin.join(", "));
      process.exit(1);
    }
    console.log(`tools/list contract ok: ${tools.length} tools with schemas`);
    process.exit(0);
  }
});

for (const message of [
  { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "contract", version: "0" } } },
  { jsonrpc: "2.0", method: "notifications/initialized" },
  { jsonrpc: "2.0", id: 2, method: "tools/list" },
]) {
  child.stdin.write(`${JSON.stringify(message)}\n`);
}
