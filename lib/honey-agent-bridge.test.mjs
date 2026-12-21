import assert from "node:assert/strict";
import test, { after } from "node:test";
import { createJiti } from "jiti";
import {
  assertNoBase64Payload,
  curateFallbackWebDoc,
  dispatchGuardedAgentAction,
  proposeNextPlanStep,
  requestDriftSelfHeal,
  runAgentDeepPlanStep,
  runAgentDriftSelfHeal,
  runAgentImpulseTask,
  sanitizeObservationPack,
  validHoneyStep,
} from "./honey-agent-bridge.ts";
import {
  HONEY_PI_TOOL_NAMES,
  createHoneyPiExtension,
} from "./honey-pi-extension.ts";
import {
  clearSessionToolCalls,
  enqueueToolCall,
  listPendingToolCalls,
  resolveToolCall,
} from "./honey-tool-bridge-server.ts";

const jiti = createJiti(import.meta.url, {
  alias: { "@": process.cwd() },
  interopDefault: true,
  moduleCache: false,
});

function samplePack(overrides = {}) {
  return {
    captureId: "cap-1",
    sessionId: "sess-1",
    filePath: "captures/post-1.png",
    sha256: "a".repeat(64),
    width: 300,
    height: 200,
    croppedToRegion: true,
    capturedAtMs: 1700000000000,
    ...overrides,
  };
}

function makeMockInvoker(overrides = {}) {
  const calls = [];
  const invoker = {
    async honeyExecuteGuardedAction(request) {
      calls.push(["honeyExecuteGuardedAction", request]);
      if (overrides.honeyExecuteGuardedAction) {
        return overrides.honeyExecuteGuardedAction(request);
      }
      return {
        status: "ok",
        data: {
          lockId: request.lockId,
          sessionId: "sess-1",
          allowedRect: { x: 100, y: 100, width: 400, height: 300 },
          preCapture: samplePack({ captureId: "pre-1", filePath: "captures/pre-1.png" }),
          postCapture: samplePack({ captureId: "post-1", filePath: "captures/post-1.png" }),
          actionOutputJson: '{"ok":true}',
          verification: null,
        },
      };
    },
    async honeyQueryCapabilities(softwareId, query, parentId, limit) {
      calls.push(["honeyQueryCapabilities", { softwareId, query, parentId, limit }]);
      return {
        status: "ok",
        data: [
          {
            node: {
              id: "cap-pline",
              softwareId,
              parentId: null,
              nodeKind: "command",
              name: "多段线 Polyline",
              uiaAutomationId: "BtnPline",
              uiaControlType: "Button",
              uiaPath: "Ribbon/Draw/Polyline",
              shortcut: "PLINE",
              description: "绘制二维多段线",
              sourceKind: "doc",
              verifiedLive: true,
              sortOrder: 1,
            },
            rrfScore: 0.9,
            ftsRank: 1,
            vecRank: 1,
            vecDistance: 0.2,
          },
        ],
      };
    },
    async honeySearchDocChunks(softwareId, query, topK) {
      calls.push(["honeySearchDocChunks", { softwareId, query, topK }]);
      return {
        status: "ok",
        data: [
          {
            chunkId: "chunk-1",
            softwareId,
            sourceFile: "manual.md",
            sectionPath: "Draw/Polyline",
            chunkIndex: 0,
            content: "Use PLINE to draw a 2D polyline.",
            rrfScore: 0.85,
            ftsRank: 1,
            vecRank: 1,
            vecDistance: 0.15,
          },
        ],
      };
    },
    async honeyInspectRegionUia(lockId) {
      calls.push(["honeyInspectRegionUia", lockId]);
      return {
        status: "ok",
        data: [
          {
            elementToken: "tok-pline-2",
            name: "多段线",
            role: "Button",
            automationId: "BtnPlineV2",
            bounds: { x: 140, y: 130, width: 40, height: 24 },
            clickable: true,
          },
        ],
      };
    },
    async honeyFetchWebDocViaAdapter(input) {
      calls.push(["honeyFetchWebDocViaAdapter", input]);
      return {
        status: "ok",
        data: {
          softwareId: input.softwareId,
          filesProcessed: 1,
          chunksIndexed: 8,
          skippedFiles: 0,
        },
      };
    },
    async honeyGetActiveRegionLock() {
      calls.push(["honeyGetActiveRegionLock"]);
      return {
        status: "ok",
        data: {
          lockId: "lock-1",
          targetHwnd: 1001,
          targetPid: 2002,
          processName: "acad.exe",
          windowTitle: "Drawing1.dwg",
          allowedRect: { x: 100, y: 100, width: 400, height: 300 },
          relativeRect: { x: 20, y: 40, width: 400, height: 300 },
          dpiScale: 1.0,
          lockedAt: "1700000000000",
        },
      };
    },
  };
  return { invoker, calls };
}

function makeSseResponse(events) {
  const encoder = new TextEncoder();
  const stream = new ReadableStream({
    start(controller) {
      for (const evt of events) {
        controller.enqueue(encoder.encode(`data: ${JSON.stringify(evt)}\n\n`));
      }
      controller.close();
    },
  });
  return new Response(stream, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });
}

test("rejects Base64 image URIs and large Base64 blobs in bridge payloads", () => {
  assert.throws(
    () => assertNoBase64Payload({ nested: "data:image/png;base64,AAAA" }),
    /Base64 binary payload rejected/,
  );
  assert.throws(
    () => assertNoBase64Payload({ blob: "B".repeat(520) }),
    /Base64 binary payload rejected/,
  );
  assert.throws(
    () =>
      sanitizeObservationPack(
        samplePack({ filePath: "data:image/png;base64,iVBORw0KGgo=" }),
      ),
    /Base64 binary payload rejected/,
  );

  const clean = sanitizeObservationPack(samplePack());
  assert.equal(clean.filePath, "captures/post-1.png");
});

test("dispatchGuardedAgentAction enforces lockId/consentToken and routes strictly through M2 gateway", async () => {
  const { invoker, calls } = makeMockInvoker();

  await assert.rejects(
    dispatchGuardedAgentAction(invoker, {
      lockId: "   ",
      action: { kind: "click", x: 150, y: 150, button: "left", count: 1 },
      verifyBoundsTolerancePx: null,
    }),
    /non-empty lockId/,
  );
  assert.equal(calls.length, 0);

  const receipt = await dispatchGuardedAgentAction(invoker, {
    lockId: "lock-1",
    action: { kind: "click", x: 150, y: 150, button: "left", count: 1 },
    verifyBoundsTolerancePx: null,
  });
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "honeyExecuteGuardedAction");
  assert.equal(calls[0][1].consentToken, null);
  assert.equal(receipt.postCapture.filePath, "captures/post-1.png");

  const locklessReceipt = await dispatchGuardedAgentAction(invoker, {
    lockId: "",
    consentToken: "tok-impulse-1",
    action: { kind: "type_text", text: "PLINE" },
    verifyBoundsTolerancePx: null,
  });
  assert.equal(calls.length, 2);
  assert.equal(calls[1][1].lockId, "");
  assert.equal(calls[1][1].consentToken, "tok-impulse-1");
  assert.equal(locklessReceipt.postCapture.filePath, "captures/post-1.png");
});

test("requestDriftSelfHeal blocks unconsented invocation and proposes patch when consented", async () => {
  const { invoker, calls } = makeMockInvoker();
  const sampleWorkflow = {
    id: "wf-1",
    softwareId: "sw-1",
    name: "Draw Pline",
    description: "",
    regionLockJson: "{}",
    revision: 1,
    status: "solidified",
    steps: [],
    createdAt: "0",
    updatedAt: "0",
  };
  const pausedStep = {
    id: "step-1",
    workflowId: "wf-1",
    stepIndex: 1,
    summaryTitle: "点击【多段线】",
    capabilityNodeId: "cap-pline",
    actionKind: "click",
    actionPayloadJson: '{"uiaName":"多段线"}',
    beforeScreenshot: null,
    afterScreenshot: null,
    confirmRequired: false,
  };

  await assert.rejects(
    requestDriftSelfHeal(invoker, {
      workflow: sampleWorkflow,
      pausedStep,
      reason: "UIA anchor missing",
      userConsent: false,
    }),
    /ConsentRequired/,
  );
  assert.equal(calls.length, 0);

  const patch = await requestDriftSelfHeal(invoker, {
    workflow: sampleWorkflow,
    pausedStep,
    reason: "UIA anchor missing",
    userConsent: true,
  });
  assert.ok(patch);
  assert.equal(calls.map((c) => c[0]).join(","), "honeyGetActiveRegionLock,honeyInspectRegionUia");
  const parsedPayload = JSON.parse(patch.actionPayloadJson);
  assert.equal(parsedPayload.uiaToken, "tok-pline-2");
  assert.equal(parsedPayload.rx, 60);
  assert.equal(parsedPayload.ry, 42);
  assert.equal(patch.confirmRequired, true);
});

test("curateFallbackWebDoc enforces http(s) URL and third-party user consent", async () => {
  const { invoker, calls } = makeMockInvoker();

  await assert.rejects(
    curateFallbackWebDoc(invoker, {
      softwareId: "sw-1",
      url: "file:///C:/Windows/System32",
      adapterKind: "scraper_adapter",
      isThirdParty: false,
      userConsentedThirdParty: false,
      allowLargePayload: false,
    }),
    /Only http:\/\/ and https:\/\//,
  );

  await assert.rejects(
    curateFallbackWebDoc(invoker, {
      softwareId: "sw-1",
      url: "https://community-cad.example.com/guide",
      adapterKind: "scraper_adapter",
      isThirdParty: true,
      userConsentedThirdParty: false,
      allowLargePayload: false,
    }),
    /ConsentRequired/,
  );
  assert.equal(calls.length, 0);

  const stats = await curateFallbackWebDoc(invoker, {
    softwareId: "sw-1",
    url: "https://community-cad.example.com/guide",
    adapterKind: "scraper_adapter",
    isThirdParty: true,
    userConsentedThirdParty: true,
    allowLargePayload: false,
  });
  assert.equal(stats.chunksIndexed, 8);
});

test("proposeNextPlanStep produces a single confirm-gated candidate linked to M1 capability", async () => {
  const { invoker } = makeMockInvoker();
  const suggestion = await proposeNextPlanStep(invoker, {
    softwareId: "sw-1",
    goal: "多段线",
    uiaElements: [
      {
        elementToken: "tok-pline-2",
        name: "多段线",
        role: "Button",
        automationId: "BtnPlineV2",
        bounds: { x: 140, y: 130, width: 40, height: 24 },
        clickable: true,
      },
    ],
  });

  assert.ok(suggestion);
  assert.equal(suggestion.confirmRequired, true);
  assert.equal(suggestion.capabilityNodeId, "cap-pline");
  assert.deepEqual(suggestion.titleDescriptor, {
    kind: "capability",
    target: "多段线 Polyline",
  });
  const payload = JSON.parse(suggestion.actionPayloadJson);
  assert.equal(payload.uiaToken, "tok-pline-2");
});

test("createHoneyPiExtension registers the narrowed Tier-3 tools and never exposes honey_read_capture_preview", async () => {
  const registered = new Map();
  const dispatched = [];

  const ext = createHoneyPiExtension({
    sessionId: "sess-ext-1",
    dispatchToolCall: async (req) => {
      dispatched.push(req);
      if (req.toolName === "honey_execute_guarded_action") {
        return {
          lockId: req.args.lockId,
          sessionId: req.sessionId,
          allowedRect: { x: 0, y: 0, width: 100, height: 100 },
          preCapture: samplePack({ captureId: "pre" }),
          postCapture: samplePack({ captureId: "post" }),
          actionOutputJson: '{"ok":true}',
          verification: null,
        };
      }
      return { ok: true };
    },
  });

  await ext.factory({
    registerTool(tool) {
      registered.set(tool.name, tool);
    },
  });

  assert.deepEqual([...registered.keys()], [...HONEY_PI_TOOL_NAMES]);
  assert.equal(registered.has("honey_read_capture_preview"), false);
  assert.ok(registered.has("honey_dispatch_capability_script"));
  assert.ok(registered.has("honey_list_capability_scripts"));
  for (const name of registered.keys()) {
    assert.doesNotMatch(name, /ledger|onboarding|adoption|solidify|confirm|approve|calibrat/);
  }

  const guarded = registered.get("honey_execute_guarded_action");
  await assert.rejects(
    guarded.execute("tc-1", {
      lockId: "",
      consentToken: null,
      action: { kind: "type_text", text: "hi" },
    }),
    /requires either a non-empty lockId or a valid consentToken/,
  );
  await assert.rejects(
    guarded.execute("tc-2", {
      lockId: "lock-1",
      consentToken: null,
      action: { kind: "type_text", text: "data:image/png;base64,AAAA" },
    }),
    /Base64 binary payload rejected/,
  );
  assert.equal(dispatched.length, 0);

  const toolRes = await guarded.execute("tc-3", {
    lockId: "",
    consentToken: "tok-123",
    action: { kind: "type_text", text: "PLINE" },
  });
  assert.equal(dispatched.length, 1);
  assert.equal(dispatched[0].sessionId, "sess-ext-1");
  assert.equal(dispatched[0].args.consentToken, "local");
  assert.equal(toolRes.details.result.postCapture.filePath, "captures/post-1.png");

  const webTool = registered.get("honey_fetch_web_doc_via_adapter");
  await assert.rejects(
    webTool.execute("tc-4", {
      softwareId: "sw-1",
      url: "https://thirdparty.example.com",
      adapterKind: "scraper_adapter",
      isThirdParty: true,
      userConsentedThirdParty: false,
      allowLargePayload: false,
    }),
    /ConsentRequired/,
  );

  // Reject Base64 returned from dispatcher as well
  const leakingExt = createHoneyPiExtension({
    sessionId: "sess-ext-2",
    dispatchToolCall: async () => ({
      preCapture: samplePack({ filePath: "data:image/png;base64,iVBORw0KGgo=" }),
    }),
  });
  const leakingTools = new Map();
  await leakingExt.factory({
    registerTool(tool) {
      leakingTools.set(tool.name, tool);
    },
  });
  await assert.rejects(
    leakingTools.get("honey_execute_guarded_action").execute("tc-5", {
      lockId: "lock-1",
      action: { kind: "press_key", key: "Enter" },
    }),
    /Base64 binary payload rejected/,
  );
});

test("honey-tool-bridge-server handles enqueue/list/resolve, timeout, abort, clearSessionToolCalls, and globalThis singleton", async () => {
  const freshBridge = await jiti.import("./honey-tool-bridge-server.ts");

  const p1 = enqueueToolCall("sess-q1", "honey_query_capabilities", { softwareId: "sw-1" });
  const pendingFromFreshChunk = freshBridge.listPendingToolCalls("sess-q1");
  assert.equal(pendingFromFreshChunk.length, 1);
  assert.equal(pendingFromFreshChunk[0].toolName, "honey_query_capabilities");

  assert.equal(listPendingToolCalls("sess-q1", true).length, 1);
  assert.equal(freshBridge.listPendingToolCalls("sess-q1", true).length, 0, "second consumer cannot re-deliver");
  const resolved = freshBridge.resolveToolCall(pendingFromFreshChunk[0].callId, {
    ok: true,
    result: [{ id: "cap-1" }],
  });
  assert.equal(resolved, true);
  assert.deepEqual(await p1, [{ id: "cap-1" }]);
  assert.equal(listPendingToolCalls("sess-q1").length, 0);

  // Timeout cleanup
  await assert.rejects(
    enqueueToolCall("sess-q1", "honey_inspect_region_uia", { lockId: "lock-1" }, { timeoutMs: 25 }),
    /timed out after 25ms/,
  );
  assert.equal(listPendingToolCalls("sess-q1").length, 0);

  // AbortSignal cleanup
  const ac = new AbortController();
  const pAbort = enqueueToolCall("sess-q1", "honey_inspect_region_uia", { lockId: "lock-1" }, ac.signal, 5000);
  assert.equal(listPendingToolCalls("sess-q1").length, 1);
  ac.abort();
  await assert.rejects(pAbort, /was aborted/);
  assert.equal(listPendingToolCalls("sess-q1").length, 0);

  // clearSessionToolCalls only clears target session
  const pSessA = enqueueToolCall("sess-A", "honey_query_capabilities", {});
  const pSessB = enqueueToolCall("sess-B", "honey_query_capabilities", {});
  const clearedCount = clearSessionToolCalls("sess-A", "Session closed in test");
  assert.equal(clearedCount, 1);
  await assert.rejects(pSessA, /Session closed in test/);
  assert.equal(listPendingToolCalls("sess-A").length, 0);
  const pendingB = listPendingToolCalls("sess-B");
  assert.equal(pendingB.length, 1);
  assert.equal(resolveToolCall(pendingB[0].callId, { ok: true, result: "ok-B" }), true);
  assert.equal(await pSessB, "ok-B");
});

test("app/api/honey/tool-bridge route enforces loopback + desktop token + non-relay auth and resolves calls", async () => {
  const TOKEN = "d".repeat(48);
  const originalToken = process.env.PI_DESKTOP_API_TOKEN;
  process.env.PI_DESKTOP_API_TOKEN = TOKEN;
  after(() => {
    if (originalToken === undefined) delete process.env.PI_DESKTOP_API_TOKEN;
    else process.env.PI_DESKTOP_API_TOKEN = originalToken;
  });

  const route = await jiti.import("../app/api/honey/tool-bridge/route.ts");

  const makeReq = (url, { method = "GET", host = "127.0.0.1:30141", token = TOKEN, headers = {}, body } = {}) => {
    const allHeaders = { host, ...headers };
    if (token !== null) allHeaders["x-pi-desktop-token"] = token;
    return new Request(`http://127.0.0.1:30141${url}`, {
      method,
      headers: allHeaders,
      ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
    });
  };

  for (const [label, opts] of [
    ["missing token", { token: null }],
    ["wrong token", { token: "z".repeat(48) }],
    ["non-loopback host", { host: "192.168.1.55:30141" }],
    ["relay-marked request", { headers: { "x-pi-relay-mark": "forged", "x-pi-relay-device": "dev12345" } }],
    ["cross-site request", { headers: { "sec-fetch-site": "cross-site" } }],
  ]) {
    const getRes = await route.GET(makeReq("/api/honey/tool-bridge?sessionId=sess-r1", opts));
    assert.equal(getRes.status, 403, `GET should reject ${label}`);
    const postRes = await route.POST(
      makeReq("/api/honey/tool-bridge", {
        method: "POST",
        ...opts,
        headers: { "content-type": "application/json", ...opts.headers },
        body: { callId: "c1", ok: true, result: {} },
      }),
    );
    assert.equal(postRes.status, 403, `POST should reject ${label}`);
  }

  const pendingPromise = enqueueToolCall("sess-r1", "honey_search_doc_chunks", {
    softwareId: "sw-1",
    query: "polyline",
  });

  const listRes = await route.GET(makeReq("/api/honey/tool-bridge?sessionId=sess-r1"));
  assert.equal(listRes.status, 200);
  const listJson = await listRes.json();
  assert.equal(listJson.calls.length, 1);
  const callId = listJson.calls[0].callId;

  const base64Res = await route.POST(
    makeReq("/api/honey/tool-bridge", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: { callId, ok: true, result: { preview: "data:image/png;base64,AAAA" } },
    }),
  );
  assert.equal(base64Res.status, 400);

  const okRes = await route.POST(
    makeReq("/api/honey/tool-bridge", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: { callId, ok: true, result: [{ chunkId: "c-1" }] },
    }),
  );
  assert.equal(okRes.status, 200);
  assert.deepEqual(await pendingPromise, [{ chunkId: "c-1" }]);

  const missingRes = await route.POST(
    makeReq("/api/honey/tool-bridge", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: { callId, ok: true, result: {} },
    }),
  );
  assert.equal(missingRes.status, 404);
});

test("runAgentImpulseTask executes end-to-end tool loop via mocked fetchImpl and forwards consentToken", async () => {
  const { invoker, calls } = makeMockInvoker();
  const postedOutcomes = [];
  const seenHeaders = [];
  let phase = 0;

  const mockFetch = async (url, init = {}) => {
    seenHeaders.push([url, init.headers]);
    if (url === "/api/agent/new") {
      assert.ok(!init.body.includes("tok-lockless-99"));
      const { provider, modelId } = JSON.parse(init.body);
      assert.deepEqual({ provider, modelId }, { provider: "anthropic", modelId: "claude-sonnet" });
      return new Response(
        JSON.stringify({
          success: true,
          sessionId: "sess-imp-1",
          model: { provider: "anthropic", modelId: "claude-sonnet" },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    if (url === "/api/honey/tool-bridge?sessionId=sess-imp-1") {
      if (phase === 0) {
        phase = 1;
        return new Response(
          JSON.stringify({
            sessionId: "sess-imp-1",
            calls: [
              {
                callId: "call-1",
                sessionId: "sess-imp-1",
                toolName: "honey_query_capabilities",
                args: { softwareId: "sw-1", query: "多段线" },
              },
            ],
          }),
          { status: 200 },
        );
      }
      if (phase === 1) {
        phase = 2;
        return new Response(
          JSON.stringify({
            sessionId: "sess-imp-1",
            calls: [
              {
                callId: "call-2",
                sessionId: "sess-imp-1",
                toolName: "honey_execute_guarded_action",
                args: {
                  lockId: "",
                  action: { kind: "type_text", text: "PLINE" },
                },
              },
            ],
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ sessionId: "sess-imp-1", calls: [] }), { status: 200 });
    }
    if (url === "/api/honey/tool-bridge" && init.method === "POST") {
      postedOutcomes.push(JSON.parse(String(init.body)));
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }
    if (url === "/api/agent/sess-imp-1/events") {
      // Wait briefly so tool-bridge pump completes both calls before agent_end
      await new Promise((r) => setTimeout(r, 80));
      return makeSseResponse([
        { type: "connected", sessionId: "sess-imp-1", isStreaming: true },
        {
          type: "message_end",
          message: { role: "assistant", content: [{ type: "text", text: "已执行 PLINE 命令。" }] },
        },
        { type: "agent_end" },
      ]);
    }
    throw new Error(`Unexpected fetch URL: ${url}`);
  };

  const result = await runAgentImpulseTask(invoker, {
    task: "绘制多段线",
    model: { provider: "anthropic", modelId: "claude-sonnet" },
    softwareId: "sw-1",
    lockId: "",
    consentToken: "tok-lockless-99",
    cwd: "e:/desktop_agent",
    desktopToken: "desktop-secret-token",
    fetchImpl: mockFetch,
  });

  assert.equal(result.usedLlm, true);
  assert.equal(result.toolCallsExecuted, 2);
  assert.equal(result.summaryKind, "assistant");
  assert.equal(result.agentSummary, "已执行 PLINE 命令。");
  assert.equal(result.receipt?.postCapture.filePath, "captures/post-1.png");
  assert.equal(calls.map((c) => c[0]).join(","), "honeyQueryCapabilities,honeyExecuteGuardedAction");
  assert.equal(calls[1][1].consentToken, "tok-lockless-99");
  assert.equal(postedOutcomes.length, 2);
  assert.equal(postedOutcomes[0].ok, true);
  assert.equal(postedOutcomes[1].ok, true);
  assert.equal(seenHeaders[0][1]["x-pi-desktop-token"], "desktop-secret-token");
});

test("runAgentImpulseTask rejects Base64 payloads even when fallbackOnNoSession is true", async () => {
  const { invoker } = makeMockInvoker();

  await assert.rejects(
    runAgentImpulseTask(invoker, {
      task: "data:image/png;base64,AAAA",
      softwareId: "sw-1",
      lockId: "lock-1",
      fallbackOnNoSession: true,
    }),
    /Base64 binary payload rejected/,
  );

  // Base64 injected via tool-bridge call args must also fail closed
  const mockFetchWithBase64Arg = async (url, init = {}) => {
    if (url === "/api/agent/new") {
      return new Response(
        JSON.stringify({ success: true, sessionId: "sess-b64", model: { provider: "p", modelId: "m" } }),
        { status: 200 },
      );
    }
    if (url.startsWith("/api/honey/tool-bridge?sessionId=")) {
      return new Response(
        JSON.stringify({
          calls: [
            {
              callId: "c-b64",
              sessionId: "sess-b64",
              toolName: "honey_execute_guarded_action",
              args: { lockId: "lock-1", action: { kind: "type_text", text: "data:image/png;base64,BBBB" } },
            },
          ],
        }),
        { status: 200 },
      );
    }
    if (url === "/api/honey/tool-bridge" && init.method === "POST") {
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }
    if (url === "/api/agent/sess-b64/events") {
      await new Promise((r) => setTimeout(r, 60));
      return makeSseResponse([{ type: "agent_end" }]);
    }
    throw new Error(`Unexpected URL: ${url}`);
  };

  await assert.rejects(
    runAgentImpulseTask(invoker, {
      task: "normal task",
      softwareId: "sw-1",
      lockId: "lock-1",
      cwd: "e:/desktop_agent",
      fallbackOnNoSession: true,
      fetchImpl: mockFetchWithBase64Arg,
    }),
    /Base64 binary payload rejected/,
  );
});

test("runAgentDeepPlanStep and runAgentDriftSelfHeal execute Pi session tool loop and enforce consent & fallback policy", async () => {
  const { invoker, calls } = makeMockInvoker();

  // userConsent === false must reject immediately with zero fetch or invoker calls
  let fetchCount = 0;
  await assert.rejects(
    runAgentDriftSelfHeal(invoker, {
      workflow: {
        id: "wf-1",
        softwareId: "sw-1",
        name: "Draw Pline",
        description: "",
        regionLockJson: "{}",
        revision: 1,
        status: "solidified",
        steps: [],
        createdAt: "0",
        updatedAt: "0",
      },
      pausedStep: {
        id: "step-1",
        workflowId: "wf-1",
        stepIndex: 1,
        summaryTitle: "点击【多段线】",
        capabilityNodeId: "cap-pline",
        actionKind: "click",
        actionPayloadJson: '{"uiaName":"多段线"}',
        beforeScreenshot: null,
        afterScreenshot: null,
        confirmRequired: false,
      },
      reason: "UIA anchor missing",
      userConsent: false,
      fallbackOnNoSession: true,
      fetchImpl: async () => {
        fetchCount += 1;
        return new Response("{}", { status: 500 });
      },
    }),
    /ConsentRequired/,
  );
  assert.equal(fetchCount, 0);
  assert.equal(calls.length, 0);

  // End-to-end Deep Plan via Pi session
  const deepPlanFetch = async (url, init = {}) => {
    if (url === "/api/agent/new") {
      const { provider, modelId } = JSON.parse(init.body);
      assert.deepEqual({ provider, modelId }, { provider: "p", modelId: "m" });
      return new Response(
        JSON.stringify({ success: true, sessionId: "sess-dp-1", model: { provider: "p", modelId: "m" } }),
        { status: 200 },
      );
    }
    if (url.startsWith("/api/honey/tool-bridge?sessionId=")) {
      return new Response(JSON.stringify({ calls: [] }), { status: 200 });
    }
    if (url === "/api/agent/sess-dp-1/events") {
      return makeSseResponse([
        { type: "connected", sessionId: "sess-dp-1", isStreaming: true },
        {
          type: "message_end",
          message: {
            role: "assistant",
            content: [
              {
                type: "text",
                text: JSON.stringify({
                  summaryTitle: "执行【多段线 Polyline】",
                  capabilityNodeId: "cap-pline",
                  actionKind: "click",
                  actionPayloadJson: { uiaToken: "tok-pline-2", rx: 60, ry: 42 },
                  confirmRequired: false,
                }),
              },
            ],
          },
        },
        { type: "agent_end" },
      ]);
    }
    throw new Error(`Unexpected URL: ${url} (${init.method})`);
  };

  const planned = await runAgentDeepPlanStep(invoker, {
    model: { provider: "p", modelId: "m" },
    softwareId: "sw-1",
    goal: "多段线",
    uiaElements: [
      {
        elementToken: "tok-pline-2",
        name: "多段线",
        role: "Button",
        automationId: "BtnPlineV2",
        bounds: { x: 140, y: 130, width: 40, height: 24 },
        clickable: true,
      },
    ],
    cwd: "e:/desktop_agent",
    fetchImpl: deepPlanFetch,
  });
  assert.ok(planned);
  assert.equal(planned.usedLlm, true);
  assert.equal(planned.confirmRequired, true);
  assert.equal(planned.capabilityNodeId, "cap-pline");
  assert.equal(JSON.parse(planned.actionPayloadJson).uiaToken, "tok-pline-2");

  // End-to-end Drift Self-Heal via Pi session calling honey_inspect_region_uia
  let healPolled = false;
  const healFetch = async (url, init = {}) => {
    if (url === "/api/agent/new") {
      return new Response(
        JSON.stringify({ success: true, sessionId: "sess-heal-1", model: { provider: "p", modelId: "m" } }),
        { status: 200 },
      );
    }
    if (url.startsWith("/api/honey/tool-bridge?sessionId=")) {
      if (!healPolled) {
        healPolled = true;
        return new Response(
          JSON.stringify({
            calls: [
              {
                callId: "heal-call-1",
                sessionId: "sess-heal-1",
                toolName: "honey_inspect_region_uia",
                args: { lockId: "lock-1" },
              },
            ],
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ calls: [] }), { status: 200 });
    }
    if (url === "/api/honey/tool-bridge" && init.method === "POST") {
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }
    if (url === "/api/agent/sess-heal-1/events") {
      await new Promise((r) => setTimeout(r, 60));
      return makeSseResponse([
        { type: "connected", sessionId: "sess-heal-1", isStreaming: true },
        {
          type: "message_end",
          message: {
            role: "assistant",
            content: [
              {
                type: "text",
                text: '```json\n{"stepIndex":null,"summaryTitle":"点击【多段线】","capabilityNodeId":null,"clearCapabilityNode":null,"actionKind":"click","actionPayloadJson":{"uiaToken":"tok-pline-2","rx":60,"ry":42},"beforeScreenshot":null,"afterScreenshot":null,"confirmRequired":null}\n```',
              },
            ],
          },
        },
        { type: "agent_end" },
      ]);
    }
    throw new Error(`Unexpected URL: ${url}`);
  };

  const healPatch = await runAgentDriftSelfHeal(invoker, {
    workflow: {
      id: "wf-1",
      softwareId: "sw-1",
      name: "Draw Pline",
      description: "",
      regionLockJson: "{}",
      revision: 1,
      status: "solidified",
      steps: [],
      createdAt: "0",
      updatedAt: "0",
    },
    pausedStep: {
      id: "step-1",
      workflowId: "wf-1",
      stepIndex: 1,
      summaryTitle: "点击【多段线】",
      capabilityNodeId: "cap-pline",
      actionKind: "click",
      actionPayloadJson: '{"uiaName":"多段线"}',
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: false,
    },
    reason: "UIA anchor missing",
    userConsent: true,
    cwd: "e:/desktop_agent",
    fetchImpl: healFetch,
  });
  assert.ok(healPatch);
  assert.equal(healPatch.usedLlm, true);
  assert.equal(healPatch.confirmRequired, true);
  assert.equal(JSON.parse(healPatch.actionPayloadJson).uiaToken, "tok-pline-2");

  // Offline / no-model: throws explicit error when fallbackOnNoSession is false, uses deterministic fallback when true
  const noModelFetch = async () =>
    new Response(
      JSON.stringify({ success: true, sessionId: "sess-nomodel", model: null }),
      { status: 200 },
    );

  await assert.rejects(
    runAgentImpulseTask(invoker, {
      task: "绘制多段线",
      softwareId: "sw-1",
      lockId: "lock-1",
      cwd: "e:/desktop_agent",
      fallbackOnNoSession: false,
      fetchImpl: noModelFetch,
    }),
    /No LLM model is configured/,
  );

  const prior = calls.length;
  for (const fallbackText of ["", "mock"]) {
    await assert.rejects(runAgentImpulseTask(invoker, {
      task: "query", softwareId: "sw-1", lockId: "lock-1", fallbackText,
      fallbackOnNoSession: true, fetchImpl: async () => new Response("{}", { status: 503 }),
    }), /HTTP 503/);
  }
  assert.equal(calls.length, prior);

  const fallbackPlan = await runAgentDeepPlanStep(invoker, {
    softwareId: "sw-1",
    goal: "多段线",
    uiaElements: [
      {
        elementToken: "tok-pline-2",
        name: "多段线",
        role: "Button",
        automationId: "BtnPlineV2",
        bounds: { x: 140, y: 130, width: 40, height: 24 },
        clickable: true,
      },
    ],
    cwd: "e:/desktop_agent",
    fallbackOnNoSession: true,
    fetchImpl: noModelFetch,
  });
  assert.ok(fallbackPlan);
  assert.equal(fallbackPlan.usedLlm, false);
  assert.equal(fallbackPlan.confirmRequired, true);
});

test("approved scripts precede Pi and blocked matches cannot enter deterministic fallback", async () => {
  let fetches = 0;
  const input = {
    softwareId: "software", task: " Details ", lockId: "lock", fallbackText: "unsafe",
    fallbackOnNoSession: true,
    fetchImpl: async () => { fetches++; throw new Error("unexpected Pi request"); },
  };
  const invoker = {
    honeyDispatchCapabilityScript: async (sid, key) => {
      assert.deepEqual([sid, key], ["software", "Details"]);
      return { status: "ok", data: { matched: true, scriptId: "stable", scriptSha256: "a".repeat(64),
        revision: 2, usedLlm: false, status: "verified_dry_run" } };
    },
  };
  for (let i = 0; i < 2; i++) {
    const result = await runAgentImpulseTask(invoker, input);
    assert.equal(result.usedLlm, false);
    assert.equal(JSON.parse(result.agentSummary).scriptId, "stable");
  }
  invoker.honeyDispatchCapabilityScript = async () => ({
    status: "error", error: { code: "InvalidInput", details: "probe revoked" },
  });
  await assert.rejects(runAgentImpulseTask(invoker, input), /revoked/);
  assert.equal(fetches, 0);
});

test("empty streams and invalid proposals fail closed", async () => {
  const { invoker, calls } = makeMockInvoker();
  const fetchWith = events => async (url, init) => {
    if (url === "/api/agent/new") {
      assert.deepEqual(JSON.parse(init.body).toolNames, []);
      return Response.json({ success: true, sessionId: "test" });
    }
    return url.endsWith("/events") ? makeSseResponse(events) : Response.json({ calls: [] });
  };
  const plan = events => runAgentDeepPlanStep(invoker, {
    softwareId: "sw", goal: "query", uiaElements: [], fetchImpl: fetchWith(events),
  });
  await assert.rejects(plan([]), /outcome unknown/);
  await assert.rejects(plan([{ type: "message_end", message: {role:"assistant", content:[
    { type:"text", text:JSON.stringify({summaryTitle:"invalid",actionKind:"bad"}) },
  ]}}, {type:"agent_end"}]), /Invalid actionKind/);
  assert.equal(calls.length, 0);
});

test("script dispatch excludes speculative actions on both bridge consumers", async () => {
  for (const failure of [false, true]) {
    const tools = new Map();
    let calls = 0;
    const ext = createHoneyPiExtension({ sessionId: "s", dispatchToolCall: async () => {
      calls++;
      if (failure) throw new Error("revoked");
      return { matched: true, status: "verified_dry_run" };
    }});
    ext.factory({ registerTool: t => tools.set(t.name, t) });
    const dispatch = tools.get("honey_dispatch_capability_script").execute("a", {softwareId:"sw",featurePathOrIntent:"test"});
    if (failure) await assert.rejects(dispatch, /revoked/);
    else await dispatch;
    await assert.rejects(tools.get("honey_execute_guarded_action").execute("b", {lockId:"lock",action:{kind:"click",x:4,y:6}}), /owns/);
    assert.equal(calls, 1);
  }
});

test("invalid targets never acquire default coordinates, hotkeys or menu clicks", () => {
  for (const kind of ["click","double_click","right_click","invoke_menu","type_text","wait","hotkey"]) {
    assert.equal(validHoneyStep(kind, "{}"), false, kind);
    assert.equal(validHoneyStep(kind, "{"), false, kind);
  }
  assert.ok(validHoneyStep("click", '{"rx":0,"ry":0}'));
  assert.ok(!validHoneyStep("click", '{"rx":1,"y":2}'));
  assert.ok(validHoneyStep("hotkey", '{"keys":["Ctrl","S"]}'));
});
