import { Type } from "typebox";
import { defineTool, type InlineExtension } from "@earendil-works/pi-coding-agent";
import { assertNoBase64Payload, sanitizeObservationPack } from "./honey-agent-bridge.ts";
import type { ObservationPack } from "./honey-bindings";

export const HONEY_PI_EXTENSION_NAME = "honey-desktop-tools";

export const HONEY_PI_TOOL_NAMES = [
  "honey_list_capability_scripts",
  "honey_dispatch_capability_script",
  "honey_query_capabilities",
  "honey_search_doc_chunks",
  "honey_inspect_region_uia",
  "honey_execute_guarded_action",
  "honey_fetch_web_doc_via_adapter",
] as const;

export type HoneyPiToolName = (typeof HONEY_PI_TOOL_NAMES)[number];

export type HoneyPiToolDispatcher = (input: {
  sessionId: string;
  toolName: HoneyPiToolName;
  args: Record<string, unknown>;
  signal?: AbortSignal;
}) => Promise<unknown>;

export interface HoneyPiExtensionOptions {
  sessionId: string;
  dispatchToolCall: HoneyPiToolDispatcher;
}

function formatToolText(payload: unknown): string {
  if (typeof payload === "string") return payload;
  try {
    return JSON.stringify(payload, null, 2);
  } catch {
    return String(payload);
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function sanitizeGuardedActionResult(result: unknown): unknown {
  assertNoBase64Payload(result, "honey_execute_guarded_action.result");
  if (!isRecord(result)) return result;

  const sanitized: Record<string, unknown> = { ...result };
  if ("preCapture" in result && result.preCapture !== undefined && result.preCapture !== null) {
    sanitized.preCapture = sanitizeObservationPack(result.preCapture as ObservationPack);
  }
  if ("postCapture" in result && result.postCapture !== undefined && result.postCapture !== null) {
    sanitized.postCapture = sanitizeObservationPack(result.postCapture as ObservationPack);
  }
  return sanitized;
}

const guardedActionSchema = Type.Union([
  Type.Object({
    kind: Type.Literal("click"),
    x: Type.Number(),
    y: Type.Number(),
    button: Type.Optional(Type.Union([Type.String(), Type.Null()])),
    count: Type.Optional(Type.Union([Type.Integer({ minimum: 1 }), Type.Null()])),
  }),
  Type.Object({
    kind: Type.Literal("click_and_type"),
    x: Type.Number(),
    y: Type.Number(),
    text: Type.String(),
  }),
  Type.Object({
    kind: Type.Literal("double_click"),
    x: Type.Number(),
    y: Type.Number(),
  }),
  Type.Object({
    kind: Type.Literal("right_click"),
    x: Type.Number(),
    y: Type.Number(),
  }),
  Type.Object({
    kind: Type.Literal("drag"),
    from_x: Type.Number(),
    from_y: Type.Number(),
    to_x: Type.Number(),
    to_y: Type.Number(),
  }),
  Type.Object({
    kind: Type.Literal("scroll"),
    x: Type.Number(),
    y: Type.Number(),
    direction: Type.String(),
    amount: Type.Number(),
  }),
  Type.Object({
    kind: Type.Literal("type_text"),
    text: Type.String(),
  }),
  Type.Object({
    kind: Type.Literal("hotkey"),
    keys: Type.Array(Type.String()),
  }),
  Type.Object({
    kind: Type.Literal("press_key"),
    key: Type.String(),
  }),
  Type.Object({
    kind: Type.Literal("invoke_element"),
    element_token: Type.String(),
  }),
]);

/**
 * Registers the narrowed Tier-3 Honey tools on a Pi Agent session.
 * Never registers `honey_read_capture_preview` or exposes raw PNG Base64 blobs.
 */
export function createHoneyPiExtension(options: HoneyPiExtensionOptions): InlineExtension {
  const resolveSessionId = (ctx?: { sessionManager?: { getSessionId?: () => string } }) =>
    ctx?.sessionManager?.getSessionId?.() || options.sessionId;

  return {
    name: HONEY_PI_EXTENSION_NAME,
    factory: (pi) => {
      // Claim synchronously before dispatch. Only an explicit miss allows exploration.
      let owner: "script" | "action" | undefined;
      pi.on?.("agent_start", () => { owner = undefined; });
      pi.registerTool(defineTool({
        name: "honey_list_capability_scripts",
        label: "Honey capability scripts",
        description: "Look up recorded paths and intents before exploring. Only a missing recipe permits exploration.",
        parameters: Type.Object({ softwareId: Type.String({ minLength: 1 }) }),
        async execute(_id, params, signal, _update, ctx) {
          const result = await options.dispatchToolCall({
            sessionId: resolveSessionId(ctx), toolName: "honey_list_capability_scripts", args: params, signal,
          });
          return { content: [{ type: "text", text: formatToolText(result) }], details: { result } };
        },
      }));
      pi.registerTool(defineTool({
        name: "honey_dispatch_capability_script",
        label: "Honey dispatch capability script",
        description: "Dispatch the approved revision for a requested path or intent. Stop on any error or match. A verified dry run sends no desktop input.",
        parameters: Type.Object({
          softwareId: Type.String({ minLength: 1 }),
          featurePathOrIntent: Type.String({ minLength: 1 }),
        }),
        async execute(_id, params, signal, _update, ctx) {
          if (owner) throw new Error("[AdapterDenied] This run already has an execution owner.");
          owner = "script";
          const result = await options.dispatchToolCall({
            sessionId: resolveSessionId(ctx), toolName: "honey_dispatch_capability_script", args: params, signal,
          });
          if (isRecord(result) && result.matched === false && result.status === "no_match") owner = undefined;
          return { content: [{ type: "text", text: formatToolText(result) }], details: { result } };
        },
      }));
      pi.registerTool(
        defineTool({
          name: "honey_query_capabilities",
          label: "Honey Query Capabilities",
          description:
            "Search registered software capability nodes (ribbon tabs, toolbars, commands, shortcuts) by query and optional parentId.",
          parameters: Type.Object({
            softwareId: Type.String({ description: "Registered Honey software asset ID." }),
            query: Type.Optional(Type.Union([Type.String(), Type.Null()], { description: "Search query text." })),
            parentId: Type.Optional(Type.Union([Type.String(), Type.Null()], { description: "Optional parent node ID filter." })),
            topK: Type.Optional(
              Type.Union([Type.Integer({ minimum: 1, maximum: 50 }), Type.Null()], {
                description: "Max capability hits (default 8).",
              }),
            ),
          }),
          async execute(_toolCallId, params, signal, _onUpdate, ctx) {
            const result = await options.dispatchToolCall({
              sessionId: resolveSessionId(ctx),
              toolName: "honey_query_capabilities",
              args: {
                softwareId: params.softwareId,
                query: params.query ?? null,
                parentId: params.parentId ?? null,
                topK: params.topK ?? 8,
              },
              signal,
            });
            return {
              content: [{ type: "text", text: formatToolText(result) }],
              details: { result },
            };
          },
        }),
      );

      pi.registerTool(
        defineTool({
          name: "honey_search_doc_chunks",
          label: "Honey Search Docs",
          description:
            "Search indexed documentation chunks (hybrid FTS5 BM25 + vector KNN) for a registered Honey software asset.",
          parameters: Type.Object({
            softwareId: Type.String({ description: "Registered Honey software asset ID." }),
            query: Type.String({ description: "Documentation search query." }),
            topK: Type.Optional(Type.Integer({ minimum: 1, maximum: 50, description: "Max hits (default 6)." })),
          }),
          async execute(_toolCallId, params, signal, _onUpdate, ctx) {
            const result = await options.dispatchToolCall({
              sessionId: resolveSessionId(ctx),
              toolName: "honey_search_doc_chunks",
              args: {
                softwareId: params.softwareId,
                query: params.query,
                topK: params.topK ?? 6,
              },
              signal,
            });
            return {
              content: [{ type: "text", text: formatToolText(result) }],
              details: { result },
            };
          },
        }),
      );

      pi.registerTool(
        defineTool({
          name: "honey_inspect_region_uia",
          label: "Honey Inspect Region UIA",
          description:
            "Inspect clickable UI Automation elements strictly inside the currently bound active region lock.",
          parameters: Type.Object({
            lockId: Type.String({ description: "Active region lock ID from Honey." }),
          }),
          async execute(_toolCallId, params, signal, _onUpdate, ctx) {
            const result = await options.dispatchToolCall({
              sessionId: resolveSessionId(ctx),
              toolName: "honey_inspect_region_uia",
              args: { lockId: params.lockId },
              signal,
            });
            return {
              content: [{ type: "text", text: formatToolText(result) }],
              details: { result },
            };
          },
        }),
      );

      pi.registerTool(
        defineTool({
          name: "honey_execute_guarded_action",
          label: "Honey Execute Guarded Action",
          description:
            "Execute a single bounded desktop action through Honey's 4-step hard bounds interceptor (or single-use Impulse consentToken) and return sanitized ObservationPack file handles without Base64.",
          parameters: Type.Object({
            lockId: Type.Optional(
              Type.String({
                description: "Active region lock ID (leave empty only when using a valid single-use consentToken).",
              }),
            ),
            consentToken: Type.Optional(
              Type.Union([Type.String(), Type.Null()], {
                description: "Use the literal local for a single-use local grant. Never supply credentials.",
              }),
            ),
            action: guardedActionSchema,
          }),
          async execute(_toolCallId, params, signal, _onUpdate, ctx) {
            assertNoBase64Payload(params, "honey_execute_guarded_action.args");
            const lockId = (params.lockId ?? "").trim();
            const consentToken = typeof params.consentToken === "string" ? params.consentToken.trim() : "";
            if (!lockId && !consentToken) {
              throw new Error(
                "[OutOfRegion] honey_execute_guarded_action requires either a non-empty lockId or a valid consentToken.",
              );
            }

            if (owner === "script") throw new Error("[AdapterDenied] Script dispatch owns this run.");
            owner = "action";
            const rawResult = await options.dispatchToolCall({
              sessionId: resolveSessionId(ctx),
              toolName: "honey_execute_guarded_action",
              args: {
                lockId,
                consentToken: consentToken ? "local" : null,
                action: params.action,
              },
              signal,
            });
            const sanitized = sanitizeGuardedActionResult(rawResult);
            return {
              content: [{ type: "text", text: formatToolText(sanitized) }],
              details: { result: sanitized },
            };
          },
        }),
      );

      pi.registerTool(
        defineTool({
          name: "honey_fetch_web_doc_via_adapter",
          label: "Honey Fetch Web Doc",
          description:
            "Fetch and index web documentation strictly through a policy-checked Tier-2 adapter (http/https only, third-party requires userConsentedThirdParty=true).",
          parameters: Type.Object({
            softwareId: Type.String({ description: "Registered Honey software asset ID." }),
            url: Type.String({ description: "http:// or https:// documentation URL." }),
            adapterKind: Type.Union([Type.Literal("scraper_adapter"), Type.Literal("browser_adapter")]),
            isThirdParty: Type.Boolean({ description: "Whether the URL is third-party documentation." }),
            userConsentedThirdParty: Type.Boolean({ description: "Explicit user consent for third-party docs." }),
            allowLargePayload: Type.Boolean({ description: "Whether large payloads are allowed." }),
          }),
          async execute(_toolCallId, params, signal, _onUpdate, ctx) {
            let parsedUrl: URL;
            try {
              parsedUrl = new URL(params.url.trim());
            } catch {
              throw new Error("[InvalidInput] Web doc URL must be a valid http(s) URL.");
            }
            if (parsedUrl.protocol !== "http:" && parsedUrl.protocol !== "https:") {
              throw new Error("[AdapterDenied] Only http:// and https:// URLs are permitted.");
            }
            if (params.isThirdParty && !params.userConsentedThirdParty) {
              throw new Error(
                "[ConsentRequired] Fetching third-party web documentation requires explicit user consent.",
              );
            }

            const result = await options.dispatchToolCall({
              sessionId: resolveSessionId(ctx),
              toolName: "honey_fetch_web_doc_via_adapter",
              args: {
                softwareId: params.softwareId,
                url: params.url,
                adapterKind: params.adapterKind,
                isThirdParty: params.isThirdParty,
                userConsentedThirdParty: params.userConsentedThirdParty,
                allowLargePayload: params.allowLargePayload,
              },
              signal,
            });
            return {
              content: [{ type: "text", text: formatToolText(result) }],
              details: { result },
            };
          },
        }),
      );
    },
  };
}
