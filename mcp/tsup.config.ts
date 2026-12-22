import { defineConfig } from "tsup";

// MCP-клиенты запускают файл из `bin` напрямую: без shebang npm-шим падает
// в shell («import: not found»), поэтому строка добавляется в собранный бандл.
export default defineConfig({
  entry: ["src/index.ts"],
  format: ["esm"],
  target: "node20",
  clean: true,
  banner: { js: "#!/usr/bin/env node" },
});
