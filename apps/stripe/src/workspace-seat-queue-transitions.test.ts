import { PGlite } from "@electric-sql/pglite";
import { describe, expect, test } from "bun:test";
import type pg from "pg";

import {
  nextWorkspaceSeatEventTransition,
  processWorkspaceSeatEvent,
} from "./workspace-seat-queue";
import {
  WorkspaceSeatQuarantineError,
  type WorkspaceSeatReconciliationOutcome,
} from "./workspace-seat-reconciliation";

const boundaryAt = new Date(1_750_003_000_000);
const applied: WorkspaceSeatReconciliationOutcome = {
  state: "applied",
  subscriptionId: "sub_team",
  quantity: 2,
  prorationDate: 1_750_003_000,
};
const superseded: WorkspaceSeatReconciliationOutcome = {
  state: "superseded_noop",
  reason: "quantity_unchanged",
};
const deferred: WorkspaceSeatReconciliationOutcome = {
  state: "deferred",
  reason: "waiting_for_invoice_payment",
  retryDelaySeconds: 300,
};
function quarantined(followUpReconciliation?: {
  occurredAt: Date;
  retryDelaySeconds: number;
}): Extract<
  WorkspaceSeatReconciliationOutcome,
  { state: "quarantined_failed" }
> {
  return {
    state: "quarantined_failed",
    reason: "historical_period_mismatch",
    message: "Workspace seat event needs historical invoice reconciliation",
    followUpReconciliation,
  };
}

describe("workspace seat event transitions", () => {
  const waitingBoundary = quarantined({
    occurredAt: boundaryAt,
    retryDelaySeconds: 600,
  });
  const dueBoundary = quarantined({
    occurredAt: boundaryAt,
    retryDelaySeconds: 0,
  });
  const laterBoundary = quarantined({
    occurredAt: new Date(boundaryAt.getTime() + 1),
    retryDelaySeconds: 0,
  });
  const stillWaiting = quarantined({
    occurredAt: boundaryAt,
    retryDelaySeconds: 900,
  });
  const exhausted = quarantined();

  test.each([
    ["applied resolves", applied, undefined, { state: "resolved" }],
    ["no-op resolves", superseded, undefined, { state: "resolved" }],
    [
      "deferred waits without counting an attempt",
      deferred,
      undefined,
      { state: "waiting", retryDelaySeconds: 300 },
    ],
    [
      "quarantine outside a period boundary resolves and reports",
      waitingBoundary,
      undefined,
      { state: "resolved", quarantine: waitingBoundary },
    ],
    [
      "unreported boundary wait reports once",
      waitingBoundary,
      { reported: false },
      {
        state: "boundary_waiting",
        retryDelaySeconds: 600,
        boundaryTimestampMs: boundaryAt.getTime(),
        quarantine: waitingBoundary,
      },
    ],
    [
      "reported boundary wait stays quiet",
      waitingBoundary,
      { reported: true },
      {
        state: "boundary_waiting",
        retryDelaySeconds: 600,
        boundaryTimestampMs: boundaryAt.getTime(),
      },
    ],
    [
      "boundary proration applied resolves with the original report",
      dueBoundary,
      { reported: false, outcome: applied },
      { state: "resolved", quarantine: dueBoundary },
    ],
    [
      "reported boundary proration no-op resolves quietly",
      dueBoundary,
      { reported: true, outcome: superseded },
      { state: "resolved" },
    ],
    [
      "boundary proration waiting on payment keeps the boundary",
      dueBoundary,
      { reported: true, outcome: deferred },
      {
        state: "boundary_waiting",
        retryDelaySeconds: 300,
        boundaryTimestampMs: boundaryAt.getTime(),
      },
    ],
    [
      "later boundary rolls over immediately",
      dueBoundary,
      { reported: false, outcome: laterBoundary },
      { state: "boundary_rollover" },
    ],
    [
      "boundary proration still unsettled reports its own quarantine",
      dueBoundary,
      { reported: false, outcome: stillWaiting },
      {
        state: "boundary_waiting",
        retryDelaySeconds: 900,
        boundaryTimestampMs: boundaryAt.getTime(),
        quarantine: stillWaiting,
      },
    ],
    [
      "boundary proration without a follow-up resolves and always reports",
      dueBoundary,
      { reported: true, outcome: exhausted },
      { state: "resolved", quarantine: exhausted },
    ],
  ] as const)("%s", (_, outcome, boundary, expected) => {
    expect(
      nextWorkspaceSeatEventTransition(
        outcome,
        boundary && {
          followUp: (outcome as ReturnType<typeof quarantined>)
            .followUpReconciliation!,
          ...boundary,
        },
      ),
    ).toEqual(expected);
  });

  test("an outcome outside the reconciliation contract throws so the event backs off", () => {
    expect(() =>
      nextWorkspaceSeatEventTransition({
        state: "unknown",
      } as unknown as WorkspaceSeatReconciliationOutcome),
    ).toThrow("Unhandled workspace seat outcome");
    expect(() =>
      nextWorkspaceSeatEventTransition(dueBoundary, {
        followUp: dueBoundary.followUpReconciliation!,
        reported: false,
        outcome: {
          state: "unknown",
        } as unknown as WorkspaceSeatReconciliationOutcome,
      }),
    ).toThrow("Unhandled workspace seat boundary outcome");
    expect(() =>
      nextWorkspaceSeatEventTransition(dueBoundary, {
        followUp: dueBoundary.followUpReconciliation!,
        reported: false,
      }),
    ).toThrow();
  });
});

async function createBoundaryQueue(rejectFirst?: RegExp) {
  const db = new PGlite();
  await db.exec(`
    CREATE SCHEMA private;
    CREATE TABLE public.workspaces (
      id uuid PRIMARY KEY,
      kind text NOT NULL DEFAULT 'shared',
      stripe_customer_id text,
      deleted_at timestamptz
    );
    CREATE TABLE private.workspace_seat_billing_events (
      id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
      workspace_id uuid NOT NULL,
      customer_id text NOT NULL,
      quantity integer NOT NULL,
      occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
      processed_at timestamptz,
      attempts integer NOT NULL DEFAULT 0,
      next_attempt_at timestamptz NOT NULL DEFAULT now()
    );
  `);
  let reject = rejectFirst;
  const pool = {
    connect: async () => ({
      query: async (sql: string, params?: unknown[]) => {
        if (reject?.test(sql)) {
          reject = undefined;
          throw new Error("Query read timeout");
        }
        return db.query(sql, params);
      },
      release() {},
    }),
  } as unknown as Pick<pg.Pool, "connect">;
  const workspace = crypto.randomUUID();
  await db.query(
    "INSERT INTO public.workspaces (id, stripe_customer_id) VALUES ($1, 'cus_team')",
    [workspace],
  );
  await db.query(
    "INSERT INTO private.workspace_seat_billing_events (workspace_id, customer_id, quantity) VALUES ($1, 'cus_team', 2)",
    [workspace],
  );
  return {
    db,
    pool,
    makeDue: () =>
      db.query(
        "UPDATE private.workspace_seat_billing_events SET next_attempt_at = now() WHERE workspace_id = $1",
        [workspace],
      ),
    readRow: async () =>
      (
        await db.query<{ attempts: number; processed: boolean }>(
          "SELECT attempts, processed_at IS NOT NULL AS processed FROM private.workspace_seat_billing_events WHERE workspace_id = $1",
          [workspace],
        )
      ).rows[0],
  };
}

test("a boundary wait retried by the same worker is reported and counted once, then resolves without another report", async () => {
  const { db, pool, makeDue, readRow } = await createBoundaryQueue();
  const errors: unknown[] = [];
  const boundary = new Date(Date.now() + 3_600_000);
  try {
    const unsettled = quarantined({
      occurredAt: boundary,
      retryDelaySeconds: 600,
    });
    for (let run = 0; run < 3; run++) {
      await processWorkspaceSeatEvent(
        pool,
        async () => unsettled,
        (error) => errors.push(error),
      );
      expect(
        await processWorkspaceSeatEvent(
          pool,
          async () => unsettled,
          (error) => errors.push(error),
        ),
      ).toBe(false);
      await makeDue();
    }
    expect(errors).toHaveLength(1);
    expect(errors[0]).toBeInstanceOf(WorkspaceSeatQuarantineError);
    expect(await readRow()).toEqual({ attempts: 1, processed: false });

    await processWorkspaceSeatEvent(
      pool,
      async (_, options) =>
        options?.boundaryProrationAt
          ? applied
          : quarantined({ occurredAt: boundary, retryDelaySeconds: 0 }),
      (error) => errors.push(error),
    );
    expect(errors).toHaveLength(1);
    expect(await readRow()).toEqual({ attempts: 1, processed: true });
  } finally {
    await db.close();
  }
});

test("a boundary wait whose row update fails is still reported on the next attempt", async () => {
  const { db, pool, makeDue, readRow } = await createBoundaryQueue(
    /make_interval\(secs => \$2\)/,
  );
  const errors: unknown[] = [];
  const unsettled = quarantined({
    occurredAt: new Date(Date.now() + 3_600_000),
    retryDelaySeconds: 600,
  });
  try {
    await processWorkspaceSeatEvent(
      pool,
      async () => unsettled,
      (error) => errors.push(error),
    );
    await makeDue();
    await processWorkspaceSeatEvent(
      pool,
      async () => unsettled,
      (error) => errors.push(error),
    );
    expect(errors.map((error) => (error as Error).message)).toEqual([
      "Query read timeout",
      unsettled.message,
    ]);
    expect(await readRow()).toEqual({ attempts: 2, processed: false });
  } finally {
    await db.close();
  }
});
