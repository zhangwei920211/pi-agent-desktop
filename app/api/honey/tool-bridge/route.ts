import { NextResponse } from "next/server";
import { parseJsonWithinLimit, RequestBodyTooLargeError } from "@/lib/bounded-form-data";
import { isDesktopApiRequestAllowed } from "@/lib/desktop-api-auth";
import { isApiRequestAllowed } from "@/lib/request-security";
import { listPendingToolCalls, resolveToolCall } from "@/lib/honey-tool-bridge-server";

export const runtime = "nodejs";
export const dynamic = "force-dynamic";

const MAX_TOOL_BRIDGE_BODY_BYTES = 2 * 1024 * 1024;
const DATA_IMAGE_BASE64_RE = /data:image\/[^;\s]+;base64,/i;

function containsDataImageBase64(value: unknown): boolean {
  if (typeof value === "string") return DATA_IMAGE_BASE64_RE.test(value);
  if (Array.isArray(value)) return value.some((item) => containsDataImageBase64(item));
  if (value && typeof value === "object") {
    return Object.values(value).some((nested) => containsDataImageBase64(nested));
  }
  return false;
}

function authorize(request: Request): NextResponse | null {
  if (!isApiRequestAllowed(request) || !isDesktopApiRequestAllowed(request)) {
    return NextResponse.json({ error: "Desktop authorization required" }, { status: 403 });
  }
  return null;
}

export async function GET(request: Request) {
  const unauthorized = authorize(request);
  if (unauthorized) return unauthorized;

  const sessionId = new URL(request.url).searchParams.get("sessionId")?.trim() ?? "";
  if (!sessionId) {
    return NextResponse.json({ error: "sessionId query parameter is required" }, { status: 400 });
  }

  const calls = listPendingToolCalls(sessionId, true);
  return NextResponse.json({ sessionId, calls });
}

export async function POST(request: Request) {
  const unauthorized = authorize(request);
  if (unauthorized) return unauthorized;

  try {
    const body = (await parseJsonWithinLimit(request, MAX_TOOL_BRIDGE_BODY_BYTES)) as {
      callId?: unknown;
      ok?: unknown;
      result?: unknown;
      error?: unknown;
    } | null;

    if (!body || typeof body.callId !== "string" || !body.callId.trim() || typeof body.ok !== "boolean") {
      return NextResponse.json(
        { error: "callId (non-empty string) and ok (boolean) are required" },
        { status: 400 },
      );
    }

    if (containsDataImageBase64(body.result)) {
      return NextResponse.json(
        { error: "[AdapterDenied] Base64 image payloads are forbidden in tool-bridge results." },
        { status: 400 },
      );
    }

    const resolved = resolveToolCall(body.callId.trim(), {
      ok: body.ok,
      result: body.result,
      error: typeof body.error === "string" ? body.error : undefined,
    });

    if (!resolved) {
      return NextResponse.json(
        { error: "Pending tool call not found or already settled" },
        { status: 404 },
      );
    }

    return NextResponse.json({ ok: true, callId: body.callId.trim() });
  } catch (error) {
    if (error instanceof RequestBodyTooLargeError) {
      return NextResponse.json({ error: "Tool-bridge payload exceeds maximum size" }, { status: 413 });
    }
    return NextResponse.json(
      { error: error instanceof Error ? error.message : String(error) },
      { status: 500 },
    );
  }
}
