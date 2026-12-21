import test from "node:test";
import assert from "node:assert/strict";
import { reconcileCrossSystem } from "./reconciliation.ts";

const AS_OF = "2026-12-17T12:00:00.000Z";

test("reconciles matching and mismatching records by primary key and asOf with zero writes", async () => {
  const spans = [];
  const report = await reconcileCrossSystem({
    primaryKeyField: "id",
    asOf: AS_OF,
    maxStaleMs: 60_000,
    compareFields: ["amount", "state"],
    onSpan: (s) => spans.push(s),
    sources: [
      {
        id: "erp",
        fetch: async () => ({
          snapshotAsOf: "2026-12-17T11:59:30.000Z",
          records: [
            { id: "A1", amount: 100, state: "open" },
            { id: "A2", amount: 50, state: "closed" },
            { id: "A3", amount: 10, state: "open" },
          ],
        }),
      },
      {
        id: "bank",
        fetch: async () => ({
          snapshotAsOf: "2026-12-17T11:59:45.000Z",
          records: [
            { id: "A1", amount: 100, state: "open" },
            { id: "A2", amount: 55, state: "closed" },
            { id: "B4", amount: 9, state: "open" },
          ],
        }),
      },
    ],
  });
  assert.equal(report.status, "reconciled");
  assert.equal(report.usedLlm, false);
  assert.equal(report.writesPerformed, 0);
  assert.deepEqual(report.matchedKeys, ["A1", "A2"]);
  assert.deepEqual(report.onlyInSource.erp, ["A3"]);
  assert.deepEqual(report.onlyInSource.bank, ["B4"]);
  assert.equal(report.fieldMismatches.length, 1);
  assert.equal(report.fieldMismatches[0].primaryKey, "A2");
  assert.equal(report.fieldMismatches[0].field, "amount");
  assert.equal(spans.some((s) => s.kind === "retrieval"), true);
});

test("suspends on missing, stale, or keyless required data", async () => {
  const stale = await reconcileCrossSystem({
    primaryKeyField: "id",
    asOf: AS_OF,
    maxStaleMs: 10_000,
    compareFields: ["amount"],
    sources: [
      {
        id: "erp",
        fetch: async () => ({ snapshotAsOf: "2026-12-17T11:00:00.000Z", records: [{ id: "1", amount: 5 }] }),
      },
    ],
  });
  assert.equal(stale.status, "suspended_missing_data");
  assert.equal(stale.writesPerformed, 0);

  const keyless = await reconcileCrossSystem({
    primaryKeyField: "id",
    asOf: AS_OF,
    maxStaleMs: 60_000,
    compareFields: ["amount"],
    sources: [
      {
        id: "erp",
        fetch: async () => ({ snapshotAsOf: AS_OF, records: [{ amount: 5 }] }),
      },
    ],
  });
  assert.equal(keyless.status, "suspended_missing_data");
  assert.match(keyless.missingReasons[0], /missing primary key/);

  const missingSrc = await reconcileCrossSystem({
    primaryKeyField: "id",
    asOf: AS_OF,
    maxStaleMs: 60_000,
    compareFields: ["amount"],
    sources: [
      {
        id: "erp",
        fetch: async () => ({ snapshotAsOf: AS_OF, records: [], missing: true }),
      },
    ],
  });
  assert.equal(missingSrc.status, "suspended_missing_data");
});
