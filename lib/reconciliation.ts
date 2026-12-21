import { executeReadOnlyWithRetry } from "./tool-retry.ts";
import type { TraceSpan } from "./task-trace.ts";

export interface ReconciliationSourceResult {
  snapshotAsOf: string;
  records: Array<Record<string, unknown>>;
  missing?: boolean;
}

export interface ReconciliationSource {
  id: string;
  required?: boolean;
  indexVersion?: string;
  fetch: (asOf: string) => Promise<ReconciliationSourceResult>;
}

export interface ReconciliationInput {
  sessionId?: string;
  primaryKeyField: string;
  asOf: string;
  maxStaleMs: number;
  compareFields: string[];
  sources: ReconciliationSource[];
  onSpan?: (span: TraceSpan) => void;
}

export interface FieldMismatch {
  primaryKey: string;
  field: string;
  values: Record<string, unknown>;
}

export interface ReconciliationReport {
  status: "reconciled" | "suspended_missing_data";
  asOf: string;
  primaryKeyField: string;
  usedLlm: false;
  writesPerformed: 0;
  matchedKeys: string[];
  onlyInSource: Record<string, string[]>;
  fieldMismatches: FieldMismatch[];
  missingReasons: string[];
  summary: string;
}

/**
 * Performs fixed read-only cross-system reconciliation keyed by primary key and
 * as-of timestamp. Suspends explicitly (`suspended_missing_data`) whenever any
 * required source or key is missing or stale. Zero writes, zero LLM calls.
 */
export async function reconcileCrossSystem(
  input: ReconciliationInput,
): Promise<ReconciliationReport> {
  const sessionId = input.sessionId ?? "reconcile";
  const asOfMs = Date.parse(input.asOf);
  const missingReasons: string[] = [];

  if (!Number.isFinite(asOfMs)) {
    return {
      status: "suspended_missing_data",
      asOf: input.asOf,
      primaryKeyField: input.primaryKeyField,
      usedLlm: false,
      writesPerformed: 0,
      matchedKeys: [],
      onlyInSource: {},
      fieldMismatches: [],
      missingReasons: [`Invalid asOf timestamp: ${input.asOf}`],
      summary: `Reconciliation suspended: invalid asOf timestamp (${input.asOf}).`,
    };
  }
  if (!input.sources.length) {
    return {
      status: "suspended_missing_data",
      asOf: input.asOf,
      primaryKeyField: input.primaryKeyField,
      usedLlm: false,
      writesPerformed: 0,
      matchedKeys: [],
      onlyInSource: {},
      fieldMismatches: [],
      missingReasons: ["No reconciliation sources provided."],
      summary: "Reconciliation suspended: no read-only sources configured.",
    };
  }

  const maps = new Map<string, Map<string, Record<string, unknown>>>();
  for (const source of input.sources) {
    const required = source.required !== false;
    const started = Date.now();
    try {
      const { value: fetched } = await executeReadOnlyWithRetry(
        () => source.fetch(input.asOf),
        { baseDelayMs: 0 },
      );
      input.onSpan?.({
        sessionId,
        kind: "retrieval",
        name: `reconcile:${source.id}`,
        at: started,
        durationMs: Math.max(0, Date.now() - started),
        result: fetched.missing ? "failed" : "ok",
        meta: {
          source: source.id,
          indexVersion: source.indexVersion ?? "v1",
          asOf: fetched.snapshotAsOf,
          rowCount: fetched.records.length,
        },
      });
      if (fetched.missing) {
        if (required) missingReasons.push(`Source ${source.id} reported missing snapshot.`);
        continue;
      }
      const snapMs = Date.parse(fetched.snapshotAsOf);
      if (!Number.isFinite(snapMs) || asOfMs - snapMs > input.maxStaleMs) {
        if (required) {
          missingReasons.push(
            `Source ${source.id} snapshot ${fetched.snapshotAsOf} is stale relative to ${input.asOf}.`,
          );
        }
        continue;
      }
      const byKey = new Map<string, Record<string, unknown>>();
      let badKey = false;
      for (const row of fetched.records) {
        const rawKey = row[input.primaryKeyField];
        if (rawKey === undefined || rawKey === null || String(rawKey).trim() === "") {
          badKey = true;
          continue;
        }
        byKey.set(String(rawKey).trim(), row);
      }
      if (badKey && required) {
        missingReasons.push(`Source ${source.id} contains rows missing primary key ${input.primaryKeyField}.`);
      }
      maps.set(source.id, byKey);
    } catch (error) {
      input.onSpan?.({
        sessionId,
        kind: "retrieval",
        name: `reconcile:${source.id}`,
        at: started,
        durationMs: Math.max(0, Date.now() - started),
        result: "failed",
        reason: error instanceof Error ? error.message : String(error),
      });
      if (required) {
        missingReasons.push(
          `Source ${source.id} failed: ${error instanceof Error ? error.message : String(error)}`,
        );
      }
    }
  }

  if (missingReasons.length > 0) {
    input.onSpan?.({
      sessionId,
      kind: "rule",
      name: "reconcile_gate",
      at: Date.now(),
      durationMs: 0,
      result: "blocked",
      branchReason: "suspended_missing_data",
      reason: missingReasons.join(" | "),
    });
    return {
      status: "suspended_missing_data",
      asOf: input.asOf,
      primaryKeyField: input.primaryKeyField,
      usedLlm: false,
      writesPerformed: 0,
      matchedKeys: [],
      onlyInSource: {},
      fieldMismatches: [],
      missingReasons,
      summary: `Reconciliation suspended (${missingReasons.length} missing/stale condition(s)): ${missingReasons.join("; ")}`,
    };
  }

  const allKeys = new Set<string>();
  for (const map of maps.values()) {
    for (const key of map.keys()) allKeys.add(key);
  }
  const sourceIds = [...maps.keys()];
  const matchedKeys: string[] = [];
  const onlyInSource: Record<string, string[]> = {};
  const fieldMismatches: FieldMismatch[] = [];
  for (const id of sourceIds) onlyInSource[id] = [];

  for (const key of [...allKeys].sort()) {
    const present = sourceIds.filter((id) => maps.get(id)!.has(key));
    if (present.length < sourceIds.length) {
      for (const id of present) onlyInSource[id].push(key);
      continue;
    }
    matchedKeys.push(key);
    for (const field of input.compareFields) {
      const values: Record<string, unknown> = {};
      const distinct = new Set<string>();
      for (const id of sourceIds) {
        const val = maps.get(id)!.get(key)![field];
        values[id] = val;
        distinct.add(JSON.stringify(val));
      }
      if (distinct.size > 1) {
        fieldMismatches.push({ primaryKey: key, field, values });
      }
    }
  }

  const summary = `Reconciled as of ${input.asOf}: matched=${matchedKeys.length}, mismatches=${fieldMismatches.length}, missing=${sourceIds.reduce((n, id) => n + onlyInSource[id].length, 0)}`;
  input.onSpan?.({
    sessionId,
    kind: "rule",
    name: "reconcile_gate",
    at: Date.now(),
    durationMs: 0,
    result: "ok",
    branchReason: "reconciled",
  });
  return {
    status: "reconciled",
    asOf: input.asOf,
    primaryKeyField: input.primaryKeyField,
    usedLlm: false,
    writesPerformed: 0,
    matchedKeys,
    onlyInSource,
    fieldMismatches,
    missingReasons: [],
    summary,
  };
}
