import assert from "node:assert/strict";
import test from "node:test";
import {
  assertNoBase64Payload,
  curateFallbackWebDoc,
  dispatchGuardedAgentAction,
  proposeNextPlanStep,
  requestDriftSelfHeal,
  sanitizeObservationPack,
} from "./honey-agent-bridge.ts";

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

function makeMockInvoker() {
  const calls = [];
  const invoker = {
    async honeyExecuteGuardedAction(request) {
      calls.push(["honeyExecuteGuardedAction", request]);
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

test("dispatchGuardedAgentAction enforces lockId and routes strictly through M2 gateway", async () => {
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
  assert.equal(receipt.postCapture.filePath, "captures/post-1.png");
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
  const payload = JSON.parse(suggestion.actionPayloadJson);
  assert.equal(payload.uiaToken, "tok-pline-2");
});
