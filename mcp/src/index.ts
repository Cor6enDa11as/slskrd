/**
 * slskrd-mcp — Soulseek search and downloads as agent tools.
 *
 * The daemon (`slskrd`) owns the protocol and the state; this server is a thin
 * adapter that turns its HTTP API into MCP tools. It holds no state of its own
 * and makes no network calls except to `slskrd`.
 *
 * Design notes that matter to a caller:
 *   - `search` returns a SMALL page by default (10). The daemon can return
 *     thousands of rows; an agent needs the best few.
 *   - `fetch` finds and downloads in one call and waits for the result, so a
 *     caller does not have to implement "search → pick → poll".
 *   - every failure carries a `code` and `retryable`, so the agent can decide
 *     between retrying and changing strategy instead of parsing prose.
 */
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { z } from "zod";

const env = process.env;
const BASE = (env.SLSKRD_URL ?? "http://127.0.0.1:5030").replace(/\/+$/, "");
const TOKEN = env.SLSKRD_API_TOKEN ?? "";

type Json = Record<string, unknown>;

async function api<T = Json>(
  path: string,
  init: RequestInit = {},
  timeoutMs = 60_000,
): Promise<T> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const headers: Record<string, string> = {
      "Content-Type": "application/json",
      ...(init.headers as Record<string, string> | undefined),
    };
    if (TOKEN) headers.Authorization = `Bearer ${TOKEN}`;
    const response = await fetch(`${BASE}${path}`, {
      ...init,
      headers,
      signal: controller.signal,
    });
    const text = await response.text();
    let body: unknown;
    try {
      body = JSON.parse(text);
    } catch {
      body = { error: text.slice(0, 500) };
    }
    if (!response.ok) {
      const detail = body as Json;
      throw Object.assign(new Error(String(detail.error ?? `HTTP ${response.status}`)), {
        code: detail.code ?? "http_error",
        retryable: detail.retryable ?? response.status >= 500,
        status: response.status,
      });
    }
    return body as T;
  } finally {
    clearTimeout(timer);
  }
}

/** Uniform failure shape: what happened, whether to try again, what to do. */
function failure(error: unknown) {
  const e = error as { message?: string; code?: string; retryable?: boolean };
  const text = JSON.stringify({
    ok: false,
    error: e.message ?? String(error),
    code: e.code ?? "error",
    retryable: e.retryable ?? false,
  });
  return { content: [{ type: "text" as const, text }], isError: true };
}

function success(payload: unknown) {
  return { content: [{ type: "text" as const, text: JSON.stringify(payload) }] };
}

const server = new McpServer({ name: "slskrd-mcp", version: "0.1.0" });

// ── search ─────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_search",
  {
    title: "Search Soulseek",
    description:
      "Search the Soulseek network for files. Returns the best candidates only (10 by default), " +
      "sorted by free upload slot and peer speed. Use `dedupe` to get one entry per track when " +
      "several peers share it. Prefer `slskrd_fetch` when you just want the file downloaded.",
    inputSchema: {
      query: z.string().describe("Artist and title, e.g. 'Korn Blind'"),
      limit: z
        .number()
        .int()
        .min(1)
        .max(200)
        .optional()
        .describe("How many candidates to return (default 10)"),
      lossless_only: z
        .boolean()
        .optional()
        .describe("Only FLAC/APE/WV/AIFF files (recommended for music)"),
      free_slot_only: z
        .boolean()
        .optional()
        .describe("Only peers with a free upload slot — those download immediately"),
      dedupe: z
        .boolean()
        .optional()
        .describe("Collapse the same track offered by several peers into one entry"),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ query, limit, lossless_only, free_slot_only, dedupe }) => {
    try {
      const body = await api("/api/searches", {
        method: "POST",
        body: JSON.stringify({
          query,
          limit: limit ?? 10,
          dedupe: dedupe ?? true,
          lossless_only: lossless_only ?? false,
          free_slot_only: free_slot_only ?? false,
        }),
      });
      return success({
        ok: true,
        ...body,
        hint:
          "Download with slskrd_fetch, or start this exact candidate with " +
          "slskrd_download using `user` and `path`.",
      });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── fetch ──────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_fetch",
  {
    title: "Find and download a track",
    description:
      "One call: search the network, pick the best peer and download the file. " +
      "Waits up to `wait_seconds` and answers either {state:'done', path, size} or " +
      "{state:'pending', id, next} which you complete with slskrd_download_status. " +
      "Use this instead of search+download when you only need the file.",
    inputSchema: {
      query: z.string().describe("Artist and title, e.g. 'Korn Blind'"),
      lossless: z
        .boolean()
        .optional()
        .describe("Prefer lossless files (default true). false widens the candidate pool."),
      wait_seconds: z
        .number()
        .int()
        .min(0)
        .max(300)
        .optional()
        .describe("How long to wait for completion before returning an id (default 60)"),
    },
  },
  async ({ query, lossless, wait_seconds }) => {
    try {
      const body = await api(
        "/api/fetch",
        {
          method: "POST",
          body: JSON.stringify({
            query,
            lossless: lossless ?? true,
            wait_seconds: wait_seconds ?? 60,
          }),
        },
        (wait_seconds ?? 60) * 1000 + 30_000,
      );
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── download from a chosen peer ────────────────────────────────────────────

server.registerTool(
  "slskrd_download",
  {
    title: "Download a specific file",
    description:
      "Start a download from a peer you already picked (from slskrd_search results). " +
      "Returns an id immediately; poll with slskrd_download_status. The daemon enforces " +
      "its own concurrency limit and will queue the request if all slots are busy.",
    inputSchema: {
      user: z.string().describe("Peer username, as returned by slskrd_search"),
      path: z.string().describe("Remote file path, as returned by slskrd_search"),
      size: z.number().int().optional().describe("File size in bytes (enables progress)"),
    },
  },
  async ({ user, path, size }) => {
    try {
      const body = await api("/api/downloads", {
        method: "POST",
        body: JSON.stringify({ user, remotePath: path, size: size ?? 0 }),
      });
      return success({
        ok: true,
        ...(body as Json),
        next: `/api/downloads/${(body as Json).downloadId}`,
        hint: "Poll with slskrd_download_status.",
      });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── status ─────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_download_status",
  {
    title: "Download status",
    description:
      "State of one download by id: State, BytesTransferred, Size, PercentComplete, ErrorMessage. " +
      "Finished downloads are 'Completed, Succeeded' or 'Completed, Errored'.",
    inputSchema: { id: z.string().describe("Download id") },
    annotations: { readOnlyHint: true },
  },
  async ({ id }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}`);
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── list ───────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_downloads",
  {
    title: "Recent downloads",
    description:
      "Recent download records, newest last. With `only_active` shows only transfers in flight.",
    inputSchema: {
      only_active: z.boolean().optional().describe("Only queued/running transfers"),
      limit: z.number().int().min(1).max(200).optional().describe("Default 20"),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ only_active, limit }) => {
    try {
      const body = (await api("/api/downloads")) as { downloads?: Json[] };
      let rows = body.downloads ?? [];
      if (only_active) {
        rows = rows.filter((row) => {
          const state = String(row.State ?? "");
          return state.startsWith("InProgress") || state.startsWith("Queued");
        });
      }
      rows = rows.slice(-(limit ?? 20));
      return success({ ok: true, returned: rows.length, downloads: rows });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── cancel ─────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_cancel",
  {
    title: "Cancel a download",
    description: "Cancel a queued or running download by id.",
    inputSchema: { id: z.string().describe("Download id") },
  },
  async ({ id }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}`, {
        method: "DELETE",
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── stats ──────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_stats",
  {
    title: "Daemon health",
    description:
      "Uptime, thread count, memory, active/pending/total downloads and the last error. " +
      "Call it first when something looks wrong, or before starting a batch.",
    inputSchema: {},
    annotations: { readOnlyHint: true },
  },
  async () => {
    try {
      const body = await api("/api/stats");
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

const transport = new StdioServerTransport();
await server.connect(transport);
