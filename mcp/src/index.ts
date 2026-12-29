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
// Версия адаптера — из package.json, не константой: иначе npx показывает старую.
import pkg from "../package.json";
import registry from "../tools.json";
import { z } from "zod";

const env = process.env;
const BASE = (env.SLSKRD_URL ?? "http://127.0.0.1:5030").replace(/\/+$/, "");
const TOKEN = env.SLSKRD_API_TOKEN ?? "";
/** Таймаут одного быстрого `api()`-вызова к демону. */
const DEFAULT_CALL_TIMEOUT_MS = 60_000;
/** Верхняя граница окна поиска, которое адаптер готов ждать.
 *
 * `search_timeout_seconds` демона не ограничен сверху (`src/config.rs`), а в
 * `/api/stats` его нет, читать конфиг адаптер не может — поэтому берём его из
 * окружения (`SLSKRD_SEARCH_TIMEOUT_SECONDS`, дефолт — заводские 15 с демона) и
 * ЖЁСТКО режем до `MAX_SEARCH_WINDOW_S`. При окне 120 с 60-секундный `api()`
 * рвал соединение: поиск доигрывался в пустоту, живой SSE-поиск отменялся, а
 * `/api/fetch` успевал создать загрузку — id терялся и передача шла «в никуда».
 */
const MAX_SEARCH_WINDOW_S = 60;
const SEARCH_WINDOW_S = (() => {
  const raw = Number(env.SLSKRD_SEARCH_TIMEOUT_SECONDS ?? 15);
  if (!Number.isFinite(raw) || raw < 1) return 15;
  return Math.min(Math.round(raw), MAX_SEARCH_WINDOW_S);
})();
/** Бюджет запроса, который ждёт поиск: окно + запас на очередь движка
 * (поиск ставится в общую очередь, поэтому дефолтные 15 с могут стать
 * «15 с + ожидание»). Ниже прежних 60 с не опускаем. */
const SEARCH_CALL_TIMEOUT_MS = Math.max(
  DEFAULT_CALL_TIMEOUT_MS,
  SEARCH_WINDOW_S * 1000 + 30_000,
);
/** Худший случай подбора в `/api/fetch` (секунды): один поиск
 * (`SEARCH_WINDOW_S`) + до трёх кандидатов по 15 с ожидания старта передачи.
 * При заводских 15 с выходит 60 — прежняя константа. */
const WORST_CASE_PICK_SECONDS = SEARCH_WINDOW_S + 45;

/// Потолок одного HTTP-вызова адаптера.
///
/// ⛔ Встроенный `fetch` (undici) обрывает ожидание заголовков на 300 с:
/// бюджет, который его превышал, превращал долгий `slskrd_fetch` в ложное
/// «демон недоступен» и терял выданный id. 240 с оставляют запас.
const MAX_SINGLE_CALL_MS = 240_000;
/** Сколько кандидатов отдавать, если агент не просил иначе. */
const DEFAULT_SEARCH_LIMIT = 10;
/** Потолок демона: `MAX_SEARCH_LIMIT` в его коде. */
const MAX_SEARCH_LIMIT = 5000;
/** Сколько записей истории по умолчанию. */
const DEFAULT_DOWNLOADS_LIMIT = 20;
/** Окно истории, когда фильтр `only_active` считает сам адаптер. */
const ACTIVE_SCAN_LIMIT = 10_000;
/** `slskrd_wait_for_download`: сколько ждать по умолчанию и потолок (секунды).
 * Потолок ниже `api()`-таймаута в 60 с не опускаем: один опрос — это GET
 * списка, он укладывается в него с запасом. */
const DEFAULT_WAIT_TIMEOUT_S = 300;
const MAX_WAIT_TIMEOUT_S = 900;
/** Интервал опроса по умолчанию; минимум 500 мс, чтобы не долбить демон. */
const DEFAULT_POLL_INTERVAL_MS = 1500;
/** Таймаут folder-вызовов. Браузинг каталога держит запрос до
 * `browse_timeout_seconds` демона (по умолчанию 90 с — оффлайн-пир съедает
 * весь таймаут), а общий `api()` режет поток через 60 с: агент получал бы
 * `timeout` от адаптера там, где демон ещё честно ждёт пира. Запас дважды
 * против дефолта демона; если таймаут в его конфиге поднят сильнее — признак
 * останется `timeout` после 150 с, `retryable: true`. */
const FOLDER_CALL_TIMEOUT_MS = 150_000;

type Json = Record<string, unknown>;

/** HTTP-код без явного `retryable` в теле: временная это беда или нет. */
function isRetryableStatus(status: number): boolean {
  return status >= 500 || status === 429 || status === 408;
}

/** Код ошибки по HTTP-статусу, когда демон не прислал свой. */
function codeForStatus(status: number): string {
  if (status === 401 || status === 403) return "unauthorized";
  if (status === 404) return "not_found";
  if (status === 400 || status === 415 || status === 422) return "bad_request";
  if (status === 409) return "conflict";
  if (status === 429) return "rate_limited";
  if (status >= 500) return "daemon_error";
  return "http_error";
}

/** Id из ответа демона, либо протокольная ошибка вместо строки "undefined". */
function requireDownloadId(body: unknown): string {
  const id = (body as Json | null)?.downloadId;
  if (typeof id !== "string" || id.length === 0) {
    throw Object.assign(
      new Error("демон принял запрос, но не вернул downloadId — id получить нечем"),
      { code: "bad_response", retryable: false },
    );
  }
  return id;
}

async function api<T = Json>(
  path: string,
  init: RequestInit = {},
  timeoutMs = DEFAULT_CALL_TIMEOUT_MS,
): Promise<T> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    // ⛔ `as Record<string, string>` терял `Headers` и массив пар — оставался
    // пустой объект, и заголовки уходили в никуда. Ни один вызов сейчас их не
    // передаёт, но «тихо пропало» — худший вариант для будущего кода.
    const headers = new Headers(init.headers);
    if (!headers.has("Content-Type")) headers.set("Content-Type", "application/json");
    if (TOKEN && !headers.has("Authorization")) headers.set("Authorization", `Bearer ${TOKEN}`);
    const response = await fetch(`${BASE}${path}`, {
      ...init,
      headers,
      signal: controller.signal,
    });
    const text = await response.text();
    let body: unknown;
    let parsed = false;
    try {
      body = JSON.parse(text);
      parsed = true;
    } catch {
      // Сырой текст не выбрасываем: ниже он станет причиной ошибки, если
      // статус неуспешный, или поводом для `bad_response`, если успешный.
    }
    if (!response.ok) {
      // ⛔ Раньше тело разбиралось ДО проверки статуса: text/plain-отказ axum
      // (`422 Failed to deserialize the JSON body into the target type`, пустой
      // 404 старого демона) объявлялся `bad_response` — «сервер сломан» вместо
      // «неверный аргумент» / «демон устарел», и `status` с телом пропадали.
      // Порядок теперь правильный: статус решает, тело только уточняет.
      const detail: Json =
        parsed && body !== null && typeof body === "object" && !Array.isArray(body)
          ? (body as Json)
          : { error: text.trim().slice(0, 300) || `HTTP ${response.status}` };
      // ⛔ `>= 500` не покрывает 429: демон (и любой посредник) отвечает так
      // при «одна операция за раз» — это временно, повтор после паузы
      // правильнее, чем смена стратегии. Найдено ревью Gemini.
      const { error: _error, code: _code, retryable: _retryable, ...rest } = detail;
      // Не-JSON тело сохраняем целиком (в пределах разумного): в нём и лежит
      // объяснение отказа.
      if (!parsed) rest.raw = text.slice(0, 300);
      throw Object.assign(new Error(String(detail.error ?? `HTTP ${response.status}`)), {
        // ⛔ Общий `http_error` склеивал «неверный токен» (чинить конфиг),
        // «id не найден» (прекратить опрос) и «демон занят» (подождать) в один
        // код — агент реагировал на все три одинаково. Найдено ревью Qwen.
        code: detail.code ?? codeForStatus(response.status),
        retryable: detail.retryable ?? isRetryableStatus(response.status),
        status: response.status,
        // Всё, что демон прислал сверх текста ошибки (id, state, query) —
        // агенту нужно: без id он не может ни проверить, ни повторить.
        detail: rest,
      });
    }
    if (!parsed) {
      // ⛔ Не-JSON при 2xx раньше уезжал агенту как {ok: true, error: "<html>"}
      // — типичный случай «SLSKRD_URL указывает на чужой сервис». Молчаливый
      // успех здесь дороже ошибки. Найдено ревью Claude.
      throw Object.assign(new Error(`не JSON в ответе ${path}: ${text.slice(0, 200)}`), {
        code: "bad_response",
        retryable: false,
        status: response.status,
      });
    }
    return body as T;
  } finally {
    clearTimeout(timer);
  }
}

/** Consume a live SSE search and return the final `done` payload plus update count. */
async function streamSearch(path: string, timeoutMs = SEARCH_CALL_TIMEOUT_MS): Promise<Json> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  try {
    const headers = new Headers();
    if (TOKEN) headers.set("Authorization", `Bearer ${TOKEN}`);
    const response = await fetch(`${BASE}${path}`, {
      headers,
      signal: controller.signal,
    });
    if (!response.ok) {
      let detail: Json = {};
      try {
        detail = JSON.parse(await response.text()) as Json;
      } catch {
        // keep generic HTTP error below
      }
      throw Object.assign(new Error(String(detail.error ?? `HTTP ${response.status}`)), {
        code: detail.code ?? codeForStatus(response.status),
        retryable: detail.retryable ?? isRetryableStatus(response.status),
        status: response.status,
      });
    }
    if (!response.body) throw new Error("поток SSE не поддерживается");
    reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    let updates = 0;
    let finalBody: Json | undefined;
    const consume = (block: string) => {
      let name = "message";
      const data: string[] = [];
      for (const rawLine of block.split("\n")) {
        const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
        if (line.startsWith("event:")) name = line.slice(6).trim();
        else if (line.startsWith("data:")) data.push(line.slice(5).trimStart());
      }
      if (!data.length) return;
      const payload = JSON.parse(data.join("\n")) as Json;
      if (name === "results") {
        updates += 1;
      } else if (name === "done") {
        finalBody = payload;
      } else if (name === "error") {
        throw Object.assign(new Error(String(payload.error ?? "search stream error")), {
          code: payload.code ?? "search_failed",
          retryable: payload.retryable ?? true,
        });
      }
    };
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      // ⛔ CRLF — легальное окончание блока по SSE-спеке, а искали ровно
      // «\n\n»: посредник, нормализующий переводы строк, превращал живой поиск
      // в вечное ожидание до таймаута. Нормализуем перед разбором.
      buf = buf.replace(/\r\n/g, "\n");
      let idx;
      while ((idx = buf.indexOf("\n\n")) >= 0) {
        consume(buf.slice(0, idx));
        buf = buf.slice(idx + 2);
        // Событие `done` — конец работы: держать соединение дальше (keep-alive,
        // комментарии-пинги) незачем, иначе успешный поиск «падал по таймауту».
        if (finalBody) break;
      }
      if (finalBody) break;
    }
    if (!finalBody) throw new Error("SSE-поток завершился без события done");
    return { ...finalBody, updates };
  } finally {
    clearTimeout(timer);
    // ⛔ На выходе по ошибке поток оставался открытым: сокет и задача поиска
    // в демоне переживали отказ, и каждый повтор агента добавлял ещё один.
    await reader?.cancel().catch(() => {});
    controller.abort();
  }
}

/** Сетевые причины отказа соединения, которые `undici` кладёт в `error.cause.code`. */
/** Имя пира: `encodeURIComponent` не кодирует точки, а разбор URL схлопывает
 * `.` и `..` — `user: ".."` уводил запрос на другой путь. */
const peerName = () =>
  z
    .string()
    .trim()
    .min(1)
    .refine((value) => value !== "." && value !== "..", {
      message: "имя пира не может быть '.' или '..'",
    });

const UNREACHABLE_CODES = new Set([
  "ECONNREFUSED",
  "ENOTFOUND",
  "ECONNRESET",
  "EHOSTUNREACH",
  "ENETUNREACH",
  "EPIPE",
  "EAI_AGAIN",
  "UND_ERR_CONNECT_TIMEOUT",
  "UND_ERR_SOCKET",
]);

/** Uniform failure shape: what happened, whether to try again, what to do. */
function failure(error: unknown) {
  const e = error as {
    message?: string;
    code?: string | number;
    retryable?: boolean;
    hint?: string;
    detail?: Record<string, unknown>;
    name?: string;
    status?: number;
    cause?: { code?: string; message?: string };
  };
  // ⛔ `fetch` не кладёт сетевую причину в `e.code`: отказ соединения — это
  // `TypeError("fetch failed")` с `code: undefined`, а `ECONNREFUSED` /
  // `ENOTFOUND` / `ECONNRESET` лежат в `e.cause.code` (`e.cause.message` —
  // `connect ECONNREFUSED 127.0.0.1:5030`). Прежний разбор читал только
  // `e.code`, поэтому ветка «демон недоступен» была недостижима: на живой
  // перезапуск демона агент видел `code:"error", retryable:false` и бросал
  // задачу вместо короткого ожидания. Числовой `AbortError` (code 20 от
  // DOMException) остаётся `timeout`.
  const cause = e.cause;
  const raw = String(e.code ?? cause?.code ?? "");
  const causeText = `${cause?.code ?? ""} ${cause?.message ?? ""}`;
  const timedOut = e.message === "This operation was aborted" || raw === "20";
  const unreachable =
    UNREACHABLE_CODES.has(raw) ||
    raw === "fetch failed" ||
    (e.name === "TypeError" && e.message === "fetch failed") ||
    [...UNREACHABLE_CODES].some((code) => causeText.includes(code));
  const code = timedOut ? "timeout" : unreachable ? "daemon_unreachable" : (e.code ?? "error");
  const retryable = e.retryable ?? (timedOut || unreachable);
  const message = e.message ?? String(error);
  // «fetch failed» без причины ничего не говорит — добавляем строку из cause.
  const fullMessage =
    unreachable && cause?.message && !message.includes(cause.message)
      ? `${message} (${cause.message})`
      : message;
  const hint =
    e.hint ??
    (unreachable
      ? "Демон недоступен или перезапускается — это временно: подожди пару секунд, " +
        "проверь slskrd_stats и повтори. Для POST сначала загляни в slskrd_downloads: " +
        "запрос мог дойти до демона."
      : timedOut
        ? "Демон мог успеть выполнить запрос: проверь slskrd_downloads" +
          " (или slskrd_stats) прежде чем повторять."
        : undefined);
  // Тело ответа демона может нести id/state (fetch: failed) — их НЕЛЬЗЯ
  // терять: иначе агент не может ни проверить, ни повторить именно её.
  const text = JSON.stringify({
    ok: false,
    error: fullMessage,
    code,
    retryable,
    ...(typeof e.status === "number" ? { status: e.status } : {}),
    ...(e.detail ?? {}),
    ...(hint ? { hint } : {}),
  });
  return {
    content: [{ type: "text" as const, text: clampJson(JSON.parse(text), false) }],
    isError: true,
  };
}

/// Потолок ответа инструмента.
///
/// ⛔ Контракт 4 («ответ ограничен») не был реализован вовсе: `limit: 5000`
/// — легальный аргумент, и 5000 строк с атрибутами уезжали в контекст агента
/// целиком, а `detail` ошибки spread-ился без предела. 48 КБ — примерно 12k
/// токенов: дальше агент уже не читает, а платит.
const MAX_RESPONSE_BYTES = 48_000;

function clampJson(payload: unknown, ok: boolean): string {
  const text = JSON.stringify(payload);
  if (Buffer.byteLength(text, "utf8") <= MAX_RESPONSE_BYTES) return text;
  return JSON.stringify({
    ok,
    truncated: true,
    bytes: Buffer.byteLength(text, "utf8"),
    hint: "ответ обрезан: сузьте запрос (limit/query) или читайте по одному id",
    preview: text.slice(0, MAX_RESPONSE_BYTES - 512),
  });
}

function success(payload: unknown) {
  return { content: [{ type: "text" as const, text: clampJson(payload, true) }] };
}

const server = new McpServer({ name: "slskrd-mcp", version: pkg.version });

// ── счётчик вызовов ────────────────────────────────────────────────────────
// Каждый вызов отмечается в демоне (`POST /api/mcp/calls`): по этим счётчикам
// видно, какие инструменты действительно используются, а какие мертвы.
// Отправка best-effort: недоступный демон не должен ломать сам инструмент.
function noteCall(tool: string, ok: boolean): void {
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  if (TOKEN) headers.Authorization = `Bearer ${TOKEN}`;
  // ⛔ Единственный вызов без таймаута: молчащий демон оставлял запрос
  // навсегда, и сервер не выходил после закрытия stdin.
  void fetch(`${BASE}/api/mcp/calls`, {
    method: "POST",
    headers,
    body: JSON.stringify({ tool, ok }),
    keepalive: true,
    signal: AbortSignal.timeout(3000),
  }).catch(() => {});
}

// Обёртка вокруг registerTool вместо правки 23 обработчиков: имя инструмента
// и исход известны в одном месте.
// Поверхность инструментов: `core` — девять для обычного агентского цикла,
// `all` — весь набор (по умолчанию, как было). Разрушающие инструменты можно
// выключить отдельно: SLSKRD_MCP_ALLOW_DESTRUCTIVE=0.
// ⛔ Опечатка в `SLSKRD_MCP_SURFACE` молча включала полную поверхность, а
// `ALLOW_DESTRUCTIVE=false` её НЕ выключал (сравнение было только с "0"):
// оператор ставил защиту и не получал её.
const RAW_SURFACE = (process.env.SLSKRD_MCP_SURFACE ?? "all").trim().toLowerCase();
const surface = RAW_SURFACE === "core" ? "core" : "all";
if (RAW_SURFACE !== "all" && RAW_SURFACE !== "core") {
  console.error(`slskrd-mcp: неизвестное SLSKRD_MCP_SURFACE="${RAW_SURFACE}", используется all`);
}

const FALSY = new Set(["0", "false", "no", "off"]);
const RAW_DESTRUCTIVE = (process.env.SLSKRD_MCP_ALLOW_DESTRUCTIVE ?? "1").trim().toLowerCase();
const allowDestructive = !FALSY.has(RAW_DESTRUCTIVE);
if (RAW_DESTRUCTIVE !== "1" && !FALSY.has(RAW_DESTRUCTIVE) && RAW_DESTRUCTIVE !== "true") {
  console.error(
    `slskrd-mcp: неизвестное SLSKRD_MCP_ALLOW_DESTRUCTIVE="${RAW_DESTRUCTIVE}", разрушающие инструменты включены`,
  );
}
function toolAllowed(name: string): boolean {
  if (surface === "core" && !registry.core.includes(name)) return false;
  if (!allowDestructive && registry.destructive.includes(name)) return false;
  return true;
}

{
  const register = server.registerTool.bind(server);
  type Register = typeof server.registerTool;
  const wrapped = ((
    name: string,
    config: Parameters<Register>[1],
    handler: (...args: never[]) => Promise<unknown>,
  ) => {
    if (!toolAllowed(name)) return undefined as never;
    return register(name as never, config, (async (...args: never[]) => {
      try {
        const result = await handler(...args);
        noteCall(name, !(result as { isError?: boolean } | undefined)?.isError);
        return result;
      } catch (error) {
        noteCall(name, false);
        throw error;
      }
    }) as never);
  }) as Register;
  (server as unknown as { registerTool: Register }).registerTool = wrapped;
}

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
        // ⛔ Демон принимает до 5000 (`MAX_SEARCH_LIMIT`) — потолок 200 здесь
        // валил пакетный запрос ДО похода к демону и заставлял агента дробить
        // работу на 25 вызовов. Найдено ревью Kimi.
        .max(MAX_SEARCH_LIMIT)
        .optional()
        .describe(
          "How many of the BEST candidates to return (default 10) — filtered, deduped " +
            "and ranked before the cut, so a larger limit does not change the order",
        ),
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
      const body = await api(
        "/api/searches",
        {
          method: "POST",
          body: JSON.stringify({
            query,
            limit: limit ?? DEFAULT_SEARCH_LIMIT,
            // ⛔ Демон по умолчанию НЕ схлопывает поверх api (SearchRequest:
            // `#[serde(default)]` = false), а адаптер молча включал dedupe.
            // Описание подаёт dedupe как опцию — контракт должен совпадать с
            // демоном, иначе агент теряет других пиров и не знает об этом.
            // Найдено ревью Gemini и повторно Qwen.
            dedupe: dedupe ?? false,
            lossless_only: lossless_only ?? false,
            free_slot_only: free_slot_only ?? false,
          }),
        },
        // ⛔ 60 с были выведены из заводских 15 с окна поиска: при
        // `search_timeout_seconds = 120` адаптер рвал соединение, а демон
        // доигрывал поиск в пустоту. Бюджет теперь из окна + запас на очередь.
        SEARCH_CALL_TIMEOUT_MS,
      );
      return success({
        ok: true,
        ...body,
        hint:
          "Download with slskrd_fetch, or start this exact candidate with " +
          "slskrd_download using `user`, `path` AND `size` — omitting size " +
          "switches off the length check, so a truncated file can look complete.",
      });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── live SSE search ───────────────────────────────────────────────────────

server.registerTool(
  "slskrd_search_live",
  {
    title: "Search Soulseek (live stream)",
    description:
      "Search through the daemon's Server-Sent Events stream (/api/searches/stream). " +
      "Same results and filters as slskrd_search, plus `updates`: how many partial result snapshots " +
      "arrived before the search window closed. MCP delivers the tool reply once, so intermediate " +
      "snapshots are counted, not pushed; the web UI consumes them live.",
    inputSchema: {
      query: z.string().describe("Artist and title, e.g. 'Korn Blind'"),
      limit: z.number().int().min(1).max(MAX_SEARCH_LIMIT).optional().describe("Default 10"),
      lossless_only: z.boolean().optional().describe("Only FLAC/APE/WV/AIFF files"),
      free_slot_only: z.boolean().optional().describe("Only peers with a free upload slot"),
      dedupe: z.boolean().optional().describe("Collapse the same track offered by several peers"),
      timeout_seconds: z
        .number()
        .int()
        .min(1)
        .max(MAX_SEARCH_WINDOW_S)
        .optional()
        .describe(
          `Search window in seconds (default and max ${SEARCH_WINDOW_S}: the adapter requires ` +
            "the daemon's `search_timeout_seconds` to be ≤ " +
            `${MAX_SEARCH_WINDOW_S}, otherwise large windows outlive the adapter's call budget)`,
        ),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ query, limit, lossless_only, free_slot_only, dedupe, timeout_seconds }) => {
    try {
      const params = new URLSearchParams({
        query,
        limit: String(limit ?? DEFAULT_SEARCH_LIMIT),
        dedupe: String(dedupe ?? false),
        lossless_only: String(lossless_only ?? false),
        free_slot_only: String(free_slot_only ?? false),
      });
      if (timeout_seconds !== undefined) params.set("timeout_seconds", String(timeout_seconds));
      // Окно поиска больше бюджета вызова означало бы обрыв SSE на середине —
      // а вместе с ним отмену поиска на стороне демона (`LiveSearch::drop`).
      const windowS = Math.min(timeout_seconds ?? SEARCH_WINDOW_S, MAX_SEARCH_WINDOW_S);
      const body = await streamSearch(
        `/api/searches/stream?${params.toString()}`,
        Math.max(SEARCH_CALL_TIMEOUT_MS, windowS * 1000 + 15_000),
      );
      return success({
        ok: true,
        ...body,
        hint:
          "Download with slskrd_fetch, or start this exact candidate with " +
          "slskrd_download using `user`, `path` AND `size`.",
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
      "Waits up to `wait_seconds` and answers one of: {state:'done', path, size}; " +
      "{state:'downloading', status, id} — the pick ALREADY happened, finish it with " +
      "slskrd_download_status instead of calling fetch again. " +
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
        .describe(
          "How long to wait for the TRANSFER once a peer is picked (default 30, the daemon's " +
            "own default). The pick itself (up to ~60 s) is added on top",
        ),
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
            // Дефолт — как у демона (default_fetch_wait = 30), а не 60:
            // один источник истины. Подбор к этому сроку не относится.
            wait_seconds: wait_seconds ?? 30,
          }),
        },
        // ⛔ Подбор у демона — не «до минуты», как писал комментарий в api.rs:
        // окно поиска (`SEARCH_WINDOW_S`) × до трёх кандидатов × 15 с ожидания
        // старта. При `wait_seconds = 0` прежние 30 с рвали соединение ровно на
        // 30-й секунде, и агент терял уже выданный id. Теперь бюджет покрывает
        // худший подбор + ожидание пользователя.
        // ⛔ Встроенный fetch в Node рвёт ожидание заголовков на 300 с. При
        // `wait_seconds = 300` бюджет получался ~375 с: соединение обрывалось
        // «демон недоступен», и агент терял уже заказанный id — повтор давал
        // вторую передачу того же файла. Держим вызов строго ниже потолка.
        Math.min(
          (WORST_CASE_PICK_SECONDS + (wait_seconds ?? 30)) * 1000 + 15_000,
          MAX_SINGLE_CALL_MS,
        ),
      );
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      const e = error as { code?: string };
      // transfer_failed помечен retryable, но правильный повтор — не второй
      // fetch (тот же поиск, слот, возможно тот же пир), а retry на ДРУГОМ
      // пире. Подсказку даём сразу, чтобы агент не изобретал цикл.
      const hint =
        e.code === "transfer_failed"
          ? "Retry with slskrd_retry (<id>) — it picks another peer; a new fetch repeats the search."
          : undefined;
      return failure(hint ? Object.assign(error as object, { hint }) : error);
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
      user: z
        .string()
        .trim()
        .min(1, "peer username is required — use slskrd_fetch to let the daemon pick a peer")
        .describe(
          "Peer username, as returned by slskrd_search. Required: an empty user makes the " +
            "daemon run a fresh autopick search on the path string and ignore `size`",
        ),
      path: z
        .string()
        .trim()
        .min(1, "remote path is required")
        .describe("Remote file path, as returned by slskrd_search"),
      size: z
        .number()
        .int()
        .min(0)
        .optional()
        .describe(
          "File size in bytes, as returned by slskrd_search. Pass it: without a size the " +
            "daemon cannot verify the downloaded length (progress and integrity check)",
        ),
      attribs: z
        .object({
          bitrate: z.number().int().nullable().optional(),
          duration: z.number().int().nullable().optional(),
          vbr: z.boolean().nullable().optional(),
          sample_rate: z.number().int().nullable().optional(),
          bit_depth: z.number().int().nullable().optional(),
        })
        .optional()
        .describe(
          "Audio attributes of this candidate from slskrd_search (stored on the " +
            "download record and shown in slskrd_download_status)",
        ),
    },
  },
  async ({ user, path, size, attribs }) => {
    try {
      // ⛔ Пустой `user` демон трактует как «найди лучшего пира по строке
      // пути» (`download_best_async`): `size` и `attribs` при этом молча
      // игнорируются, а качается другой файл у другого пира. Схема такое уже
      // не пропускает, но проверяем и здесь — вызов в обход схемы не должен
      // превращаться в автопоиск.
      if (!user.trim() || !path.trim()) {
        throw Object.assign(
          new Error(
            "user and path are required — use slskrd_fetch to let the daemon pick a peer, " +
              "or pass the peer name from slskrd_search (empty user turns the order into an autopick)",
          ),
          { code: "bad_request", retryable: false },
        );
      }
      const body = await api("/api/downloads", {
        method: "POST",
        body: JSON.stringify({
          user: user.trim(),
          remotePath: path.trim(),
          size: size ?? 0,
          ...(attribs ? { attribs } : {}),
        }),
      });
      return success({
        ok: true,
        ...(body as Json),
        // ⛔ `next` раньше содержал HTTP-путь демона, который агент вызвать
        // не может: у него только MCP-инструменты. Найдено ревью Claude и Qwen.
        // ⛔ `String(undefined)` давал агенту строку "undefined" как id — он
        // опрашивал несуществующую загрузку и получал 404. Другой демон или
        // старый бинарь могли ответить 202 без `downloadId`.
        next_tool: "slskrd_download_status",
        next_args: { id: requireDownloadId(body) },
        poll_after_seconds: 3,
        hint: "Poll with slskrd_download_status using `downloadId`.",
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
      "Finished downloads read 'Completed, <Succeeded|Errored|Cancelled>' — anything starting " +
      "with 'Completed' is final: stop polling. 'Queued, Remotely' / 'InProgress' are not.",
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
      "Recent download records, newest last. With `only_active` shows only transfers in flight. " +
      "`total` is how many records exist; when it is larger than `returned`, older ones " +
      "are out of the window — raise `limit` before concluding a download never existed.",
    inputSchema: {
      only_active: z.boolean().optional().describe("Only queued/running transfers"),
      limit: z
        .number()
        .int()
        .min(1)
        .max(200)
        .optional()
        .describe(`Default ${DEFAULT_DOWNLOADS_LIMIT}`),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ only_active, limit }) => {
    try {
      // ⛔ Фильтр `only_active` считается ЗДЕСЬ, поэтому окно нужно брать шире
      // запрошенного: срез до фильтра мог вернуть пусто, хотя активные
      // передачи были. Демон умеет `?limit=`, но история бывает длинной —
      // предпочтение отдаём его сортировке по времени, а не своему срезу.
      const wanted = limit ?? DEFAULT_DOWNLOADS_LIMIT;
      const body = (await api(
        `/api/downloads?limit=${only_active ? ACTIVE_SCAN_LIMIT : Math.max(wanted, 1)}`,
      )) as { downloads?: Json[]; total?: number };
      const total = body.total ?? body.downloads?.length ?? 0;
      // ⛔ Демон отдаёт slskd-совместимые `Id/Username/Filename/State` и
      // рядом родные `id/user/.../status` (`#[serde(flatten)]`): агенту нужен
      // ОДИН набор, иначе он берёт не то поле и получает undefined. Сводим к
      // родным полям, оставляя `State` как каноническое состояние.
      let rows = (body.downloads ?? []).map((row) => ({
        ...row,
        id: row.id ?? row.Id,
        state: row.State ?? (row.status === "cancelled" ? "Completed, Cancelled" : row.status),
      }));
      if (only_active) {
        rows = rows.filter((row) => {
          const state = String(row.state ?? "");
          return state.startsWith("InProgress") || state.startsWith("Queued");
        });
      }
      const beforeSlice = rows.length;
      rows = rows.slice(-wanted);
      // `total` и `truncated` едут наружу: молчаливый срез агент принимает
      // за полную историю и ищет в ней загрузку, которой там нет.
      return success({
        ok: true,
        returned: rows.length,
        total,
        // ⛔ `truncated` считается по ШИРИНЕ ЗАПРОШЕННОГО ОКНА, а не по
        // `total`: при `only_active` из 200 записей активных может быть 2, и
        // сравнение с `total` врало бы «всё показано», хотя окно заведомо
        // шире не станет. Найдено на живом прогоне.
        // ⛔ При `only_active` флаг всегда был `false`, хотя после фильтра
        // список ещё и срезался до `limit`: 50 активных при limit=20 выглядели
        // как «их всего 20».
        truncated: beforeSlice > rows.length || (!only_active && total > beforeSlice),
        downloads: rows,
      });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── wait for completion ────────────────────────────────────────────────────

/** Терминальные состояния в терминах демона.
 *
 * `GET /api/downloads` отдаёт записи как `SlskdDownload` (`src/state.rs`),
 * где `State` — slskd-строка из `slskd_state_name` (`src/state.rs:1335-1347`:
 * `succeeded` → "Completed, Succeeded", `failed` → "Completed, Errored",
 * `cancelled` → "Completed, Cancelled"), а родное `status` приходит рядом
 * через `#[serde(flatten)]`. Всё, что начинается с "Completed", финально;
 * сырые `succeeded|failed|cancelled` считаем так же — на случай записи без
 * slskd-проекции.
 */
const TERMINAL_STATUSES = new Set(["succeeded", "failed", "cancelled"]);

function stateOf(row: Json): string {
  const state = row.state ?? row.State;
  if (typeof state === "string" && state.length > 0) return state;
  const status = row.status;
  if (status === "cancelled") return "Completed, Cancelled";
  return typeof status === "string" ? status : "";
}

function isTerminalState(state: string): boolean {
  return state.startsWith("Completed") || TERMINAL_STATUSES.has(state);
}

server.registerTool(
  "slskrd_wait_for_download",
  {
    title: "Wait for downloads to finish",
    description:
      "Block until every given download reaches a terminal state (Completed, Succeeded / " +
      "Completed, Errored / Completed, Cancelled) or the timeout expires. Polls " +
      "GET /api/downloads for you, so an agent does not have to loop slskrd_download_status. " +
      "An unknown id fails IMMEDIATELY with code:'not_found' instead of waiting for the timeout, " +
      "and only unknown ids in a batch answer status:'not_found' once the known ones finish. " +
      "A timeout is NOT an error: it answers status:'timeout' with the current states, so you " +
      "can decide to wait again, cancel, or retry. Pass `id` for one download or `ids` for a batch.",
    inputSchema: {
      id: z.string().optional().describe("One download id (from slskrd_fetch / slskrd_download)"),
      ids: z
        .array(z.string())
        .min(1)
        .optional()
        .describe("Several download ids to wait for together — one `id` or `ids`, at least one"),
      timeout_seconds: z
        .number()
        .int()
        .min(1)
        .max(900)
        .optional()
        .describe(`Max wait in seconds (default ${DEFAULT_WAIT_TIMEOUT_S}, max ${MAX_WAIT_TIMEOUT_S})`),
      poll_interval_ms: z
        .number()
        .int()
        .min(500)
        .optional()
        .describe(`Poll interval in milliseconds (default ${DEFAULT_POLL_INTERVAL_MS}, min 500)`),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ id, ids, timeout_seconds, poll_interval_ms }) => {
    try {
      // ⛔ Пустой список id раньше означал бы «ждать нечего» и мгновенный
      // `completed` — агент решал бы, что файл готов. Требуем хотя бы один id.
      const wanted = [...new Set([...(ids ?? []), ...(id ? [id] : [])])];
      if (wanted.length === 0) {
        return failure(new Error("give id or ids"));
      }
      const timeoutMs =
        Math.min(timeout_seconds ?? DEFAULT_WAIT_TIMEOUT_S, MAX_WAIT_TIMEOUT_S) * 1000;
      const intervalMs = Math.max(poll_interval_ms ?? DEFAULT_POLL_INTERVAL_MS, 500);
      const startedAt = Date.now();
      let transient = 0;

      /** Один снимок: запрошенные записи в порядке `wanted`. */
      const snapshot = async () => {
        // Демон отдаёт историю страницей (limit ≤ 10_000): маленькая страница
        // потеряла бы старый id, и ожидание молча висело бы до таймаута.
        // Бюджет вызова зажимаем остатком ожидания: иначе один снимок на
        // медленном демоне съедал весь заявленный таймаут.
        const left = Math.max(1000, timeoutMs - (Date.now() - startedAt));
        const body = (await api(`/api/downloads?limit=${ACTIVE_SCAN_LIMIT}`, {}, left)) as {
          downloads?: Json[];
        };
        const byId = new Map<string, Json>();
        for (const row of body.downloads ?? []) {
          const rowId = row.id ?? row.Id;
          if (typeof rowId === "string") byId.set(rowId, row);
        }
        return wanted.map((id) => {
          const row = byId.get(id);
          const state = row ? stateOf(row) : "not_found";
          return {
            id,
            state,
            bytes_downloaded: Number(row?.bytes_downloaded ?? row?.BytesTransferred ?? 0),
            expected_size: Number(row?.expected_size ?? row?.Size ?? row?.size ?? 0),
            error: (row?.error ?? row?.ErrorMessage ?? null) as string | null,
          };
        });
      };

      let downloads = await snapshot();
      // ⛔ `not_found` не терминален по своей природе, и раньше опечатка в id
      // висела до самого таймаута (300 с, максимум 900). Ошибка, видимая в
      // первом же снимке, должна закрывать вызов сразу.
      if (downloads.every((row) => row.state === "not_found")) {
        // ⛔ Один снимок не доказывает отсутствие: при истории больше окна
        // (`limit=10_000`) или при гонке с только что созданной записью живой
        // id объявлялся удалённым. Перепроверяем через интервал.
        await new Promise((resolve) => setTimeout(resolve, intervalMs));
        downloads = await snapshot();
        if (downloads.every((row) => row.state === "not_found")) {
          throw Object.assign(new Error("download ids not found — check the id (or the record was deleted)"), {
            code: "not_found",
            retryable: false,
            detail: { downloads },
          });
        }
      }
      // Неизвестный id в батче не должен блокировать ожидание остальных:
      // окончание — терминальное состояние ИЛИ `not_found`.
      const settled = (row: { state: string }) =>
        isTerminalState(row.state) || row.state === "not_found";
      // Терминальность проверяем и до первого сна: завершённая запись
      // отвечает сразу, без искусственной паузы в один интервал.
      while (!downloads.every(settled)) {
        const remaining = timeoutMs - (Date.now() - startedAt);
        if (remaining <= 0) break;
        await new Promise((resolve) => setTimeout(resolve, Math.min(intervalMs, remaining)));
        if (Date.now() - startedAt >= timeoutMs) break;
        // ⛔ Любой транзиентный сбой одного опроса (рестарт демона, ECONNRESET)
        // выбрасывал весь инструмент — прогресс ожидания терялся. Терпим
        // несколько подряд в пределах бюджета, как и обещает описание.
        try {
          downloads = await snapshot();
          transient = 0;
        } catch (pollError) {
          transient += 1;
          if (transient > 3) throw pollError;
        }
      }
      const missing = downloads.filter((row) => row.state === "not_found").map((row) => row.id);
      const completed = downloads.every((row) => isTerminalState(row.state));
      return success({
        // `not_found` в ответе — не «файл готов»: этих id демон не знает.
        status: completed ? "completed" : missing.length ? "not_found" : "timeout",
        elapsed_ms: Date.now() - startedAt,
        ...(missing.length ? { missing } : {}),
        downloads,
      });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── folders ────────────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_user_folders",
  {
    title: "Peer folder listing",
    description:
      "The peer's full shared listing grouped by directory — the whole tree " +
      "browse returns, not only top level: folder names with file counts and total bytes, " +
      "without individual files. Step 1 of album browsing — open one folder exactly by name " +
      "with slskrd_folder_contents. The call blocks until the peer answers or the daemon's " +
      "browse timeout expires (offline peers therefore cost the full wait, tens of seconds).",
    inputSchema: {
      user: peerName().describe("Peer username"),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ user }) => {
    try {
      const body = await api(
        `/api/users/${encodeURIComponent(user)}/folders`,
        {},
        FOLDER_CALL_TIMEOUT_MS,
      );
      return success({
        ok: true,
        ...(body as Json),
        hint: "Pass a folder name VERBATIM (peer paths are case-sensitive) to slskrd_folder_contents.",
      });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_folder_contents",
  {
    title: "Files inside one peer folder",
    description:
      "Files of a single shared folder: name, size and the attributes the peer declared " +
      "(bitrate_kbps / duration_seconds / vbr / sample_rate_hz / bit_depth, any may be absent). Read-only inspection " +
      "before ordering the whole album with slskrd_download_folder. Same long blocking " +
      "wait as slskrd_user_folders.",
    inputSchema: {
      user: peerName().describe("Peer username"),
      folder: z
        .string()
        .describe("Folder name from slskrd_user_folders — exact spelling, including slashes"),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ user, folder }) => {
    try {
      const body = await api(
        `/api/users/${encodeURIComponent(user)}/folders/contents?folder=${encodeURIComponent(folder)}`,
        {},
        FOLDER_CALL_TIMEOUT_MS,
      );
      return success({
        ok: true,
        ...(body as Json),
        hint: "Order the whole folder with slskrd_download_folder, or single files with slskrd_download.",
      });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_download_folder",
  {
    title: "Queue a whole peer folder",
    description:
      "Start downloads for every audio file in one peer folder. Partial success is NOT an " +
      "error: the reply carries ordered / already_active / failed counters and the ids of " +
      "created downloads, so `ordered` may be 0 with already_active>0 when some transfers " +
      "run already. A folder whose listing has NO audio files (empty listing, only " +
      "covers/cues/logs) is an error with code no_audio_files, retryable:false — repeating " +
      "the same order will not help. Nothing started because every start failed is code " +
      "folder_order_failed, retryable.",
    inputSchema: {
      user: peerName().describe("Peer username"),
      folder: z
        .string()
        .describe("Folder name from slskrd_user_folders — exact spelling, including slashes"),
    },
  },
  async ({ user, folder }) => {
    try {
      const body = await api(`/api/users/${encodeURIComponent(user)}/folder-order`, {
        method: "POST",
        body: JSON.stringify({ folder }),
      }, FOLDER_CALL_TIMEOUT_MS);
      const result = body as Json;
      const ids = Array.isArray(result.download_ids) ? result.download_ids : [];
      return success({
        // Спред первым: ok выше — факт этого вызова (сюда попадает только
        // ok:true демона), а не мёртвый литерал, который тело перетирает.
        ...result,
        ok: true,
        next_tool: "slskrd_downloads",
        next_args: { only_active: true },
        hint:
          ids.length > 0
            ? "Each created download has its own id — poll slskrd_download_status by id."
            : "Nothing new queued: check ordered / already_active / failed in this reply.",
      });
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

// ── queue control: pause / resume / priority / reorder ─────────────────────

server.registerTool(
  "slskrd_queue",
  {
    title: "Waiting queue",
    description:
      "Waiting downloads in FIFO order. Each item shows id, peer, path, priority (0..9, higher runs first) " +
      "and `position` in the pending list. Active transfers (running) are not in this list.",
    inputSchema: {},
    annotations: { readOnlyHint: true },
  },
  async () => {
    try {
      const body = await api("/api/queue");
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_queue_reorder",
  {
    title: "Reorder waiting queue",
    description:
      "Set the pending queue order to exactly `ids` (a full permutation of the ids from slskrd_queue). " +
      "Order matters among equal priorities; a higher priority still jumps ahead.",
    inputSchema: {
      ids: z
        .array(z.string())
        .describe("Full list of pending download ids in the desired order"),
    },
  },
  async ({ ids }) => {
    try {
      const body = await api("/api/queue/reorder", {
        method: "POST",
        body: JSON.stringify({ ids }),
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_pause",
  {
    title: "Pause a download",
    description:
      "Pause a queued or running download. A running transfer is stopped at the peer and its slot is freed; " +
      "the downloaded partial file is kept. Resume later with slskrd_resume to continue from the same bytes.",
    inputSchema: { id: z.string().describe("Download id") },
  },
  async ({ id }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}/pause`, {
        method: "POST",
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_resume",
  {
    title: "Resume a paused download",
    description:
      "Return a paused download to the waiting queue (same id, continues the partial file). " +
      "It starts when a slot is free according to its priority.",
    inputSchema: { id: z.string().describe("Paused download id") },
  },
  async ({ id }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}/resume`, {
        method: "POST",
      });
      return success({ ok: true, ...(body as Json), next_tool: "slskrd_download_status", next_args: { id } });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_set_priority",
  {
    title: "Set queue priority",
    description:
      "Set a download's queue priority from 0 (lowest) to 9 (highest); default is 5. " +
      "Among equal priorities the waiting order is FIFO (see slskrd_queue / slskrd_queue_reorder).",
    inputSchema: {
      id: z.string().describe("Download id"),
      priority: z.number().int().min(0).max(9).describe("Priority 0..9, higher starts earlier"),
    },
  },
  async ({ id, priority }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}/priority`, {
        method: "POST",
        body: JSON.stringify({ priority }),
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── peers: reputation and ban-list ─────────────────────────────────────────

server.registerTool(
  "slskrd_peers",
  {
    title: "Peer reputation",
    description:
      "Persistent peer statistics: attempts, succeeded/failed/corrupt, success_rate, average speed, " +
      "ban state and reason. Banned peers are skipped by autopick and retry and hidden from search results. " +
      "Sorted with banned peers first, then most active.",
    inputSchema: {
      limit: z.number().int().min(1).max(5000).optional().describe("Default 200"),
      banned_only: z.boolean().optional().describe("Only banned peers"),
    },
    annotations: { readOnlyHint: true },
  },
  async ({ limit, banned_only }) => {
    try {
      const params = new URLSearchParams();
      if (limit) params.set("limit", String(limit));
      if (banned_only) params.set("banned_only", "true");
      const query = params.toString();
      const body = await api(`/api/peers${query ? `?${query}` : ""}`);
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_peer_stats",
  {
    title: "One peer's reputation",
    description: "Statistics and ban status of one peer by username.",
    inputSchema: { user: peerName().describe("Peer username") },
    annotations: { readOnlyHint: true },
  },
  async ({ user }) => {
    try {
      const body = await api(`/api/peers/${encodeURIComponent(user)}`);
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_ban_peer",
  {
    title: "Ban a peer",
    description:
      "Ban a peer: autopick and retry will never choose them again and slskrd_search hides their files " +
      "(an explicit slskrd_download with their username is still possible). Existing statistics are kept.",
    inputSchema: {
      user: peerName().describe("Peer username"),
      reason: z.string().optional().describe("Why the peer is banned"),
    },
  },
  async ({ user, reason }) => {
    try {
      const body = await api(`/api/peers/${encodeURIComponent(user)}/ban`, {
        method: "POST",
        body: JSON.stringify({ reason }),
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

server.registerTool(
  "slskrd_unban_peer",
  {
    title: "Unban a peer",
    description: "Remove a peer from the ban-list; their history stays in the reputation book.",
    inputSchema: { user: peerName().describe("Banned peer username") },
  },
  async ({ user }) => {
    try {
      const body = await api(`/api/peers/${encodeURIComponent(user)}/ban`, {
        method: "DELETE",
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── delete records ─────────────────────────────────────────────────────────

server.registerTool(
  "slskrd_delete_downloads",
  {
    title: "Delete download records",
    description:
      "Permanently delete FINISHED download records — a specific set (`ids`) or everything at once " +
      "(`all: true`, optionally narrowed by `status`). Records are removed only: pass `files: true` " +
      "to also delete each record's download directory from disk. " +
      "Queued/running transfers are never deleted: cancel them first with slskrd_cancel. " +
      "Irreversible — a deleted record cannot be retried or polled afterwards.",
    inputSchema: {
      // ⛔ Пустая строка проходила схему: `DELETE /api/downloads/` с пустым
      // сегментом — это путь СПИСКА, а не записи. Для разрушающего вызова
      // такая опечатка недопустима.
      ids: z
        .array(z.string().trim().min(1))
        .optional()
        .describe("Download ids to delete (from slskrd_downloads)"),
      all: z.boolean().optional().describe("Delete every finished record"),
      status: z
        .enum(["succeeded", "failed", "cancelled"])
        .optional()
        .describe("With all:true — narrow to one status"),
      files: z
        .boolean()
        .optional()
        .describe("Also delete the download directory from disk (default false: records only)"),
    },
  },
  async ({ ids, all, status, files }) => {
    try {
      if (!all && !(ids && ids.length)) {
        return failure(new Error("give ids or all:true"));
      }
      // ⛔ `all:true` вместе с `ids` демон трактует как «всё»: агент,
      // передавший список и флаг «на всякий случай», сносил всю историю —
      // а с `files:true` ещё и каталоги на диске.
      if (all && ids && ids.length) {
        return failure(
          Object.assign(new Error("ids и all:true взаимоисключающие — выберите одно"), {
            code: "invalid_arguments",
            retryable: false,
          }),
        );
      }
      const body = await api("/api/downloads/delete", {
        method: "POST",
        body: JSON.stringify({
          ids: ids ?? [],
          all: Boolean(all),
          status,
          files: files ?? false,
        }),
      });
      return success({ ok: true, ...(body as Json) });
    } catch (error) {
      return failure(error);
    }
  },
);

// ── retry on another peer ──────────────────────────────────────────────────

server.registerTool(
  "slskrd_retry",
  {
    title: "Retry a failed download on another peer",
    description:
      "Re-run a FAILED download by searching for the same track and picking a DIFFERENT peer. " +
      "This is the right move after a transfer_failed: a new slskrd_fetch would search, spend " +
      "a slot and possibly pick the same peer again, leaving the failed record dead. " +
      "Returns a new id; the old record points at it. Only works on a 'failed' record.",
    inputSchema: {
      id: z.string().describe("Id of the failed download (from slskrd_fetch / slskrd_downloads)"),
    },
  },
  async ({ id }) => {
    try {
      const body = await api(`/api/downloads/${encodeURIComponent(id)}/retry`, { method: "POST" });
      return success({
        ok: true,
        ...(body as Json),
        next_tool: "slskrd_download_status",
        next_args: { id: requireDownloadId(body) },
        hint: "The new download has its own id — poll that one, not the failed record.",
      });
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
      "Call it first when something looks wrong, or before starting a batch. " +
      "`version` is the DAEMON's version (taken from /api/status, because /api/stats has no " +
      "such field) — compare it, not this adapter's.",
    inputSchema: {},
    annotations: { readOnlyHint: true },
  },
  async () => {
    try {
      const body = await api("/api/stats");
      // ⛔ Описание обещало `version`, которого `/api/stats` не отдаёт
      // (`engine.stats()` его не содержит) — агент читал `undefined`. Версия
      // и признаки деградации живут в `/api/status`; берём оттуда, но
      // отсутствие этого маршрута не должно валить весь stats-вызов
      // (/api/status отвечает 503 при ошибке хранилища).
      let status: Json = {};
      let statusError: string | undefined;
      try {
        status = (await api("/api/status")) as Json;
      } catch (statusFailure) {
        // ⛔ Пустой catch превращал деградацию (503 при ошибке хранилища,
        // неверный токен) в бодрый `ok: true` без единого признака проблемы.
        // stats остаётся полезным и без статуса, но причину показываем.
        const e = statusFailure as { message?: string; code?: string | number };
        statusError = e.code ? `${String(e.code)}: ${e.message ?? ""}`.trim() : String(e.message ?? statusFailure);
      }
      return success({
        ok: true,
        ...(body as Json),
        ...(typeof status.version === "string" ? { version: status.version } : {}),
        ...(typeof status.degraded === "boolean"
          ? { degraded: status.degraded, session_loss: status.session_loss }
          : {}),
        ...(statusError ? { status_unavailable: statusError } : {}),
      });
    } catch (error) {
      return failure(error);
    }
  },
);

const transport = new StdioServerTransport();
await server.connect(transport);
