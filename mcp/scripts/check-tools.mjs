#!/usr/bin/env node
// Реестр инструментов — один список в репозитории. Скрипт сверяет его с
// реальными регистрациями: расхождение = документация/агентские описания
// разъехались с кодом, и CI падает раньше, чем это заметит пользователь.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const source = readFileSync(join(root, "src", "index.ts"), "utf8");
const registered = [...source.matchAll(/registerTool\(\s*\n?\s*"([a-z0-9_]+)"/g)].map((m) => m[1]);
const declared = JSON.parse(readFileSync(join(root, "tools.json"), "utf8")).tools;

const missing = registered.filter((name) => !declared.includes(name));
const stale = declared.filter((name) => !registered.includes(name));
if (missing.length || stale.length) {
  console.error("tools.json out of sync with src/index.ts");
  if (missing.length) console.error("  registered but not declared:", missing.join(", "));
  if (stale.length) console.error("  declared but not registered:", stale.join(", "));
  process.exit(1);
}
console.log(`tools registry ok: ${registered.length} tools`);
