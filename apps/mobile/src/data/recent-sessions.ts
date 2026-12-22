import { executeTransaction, useLiveQuery } from "@/db";
import { nowIso } from "@/lib/ids";

import {
  RECENT_SESSIONS_SQL,
  recentSessionsKey,
  REMEMBER_RECENT_SESSION_SQL,
} from "./recent-sessions-query";
import {
  mapTimelineRows,
  type TimelineRow,
  type TimelineSession,
} from "./timeline-model";

export async function rememberRecentSession(
  sessionId: string,
  accountUserId: string | null,
) {
  await executeTransaction([
    {
      sql: REMEMBER_RECENT_SESSION_SQL,
      params: [recentSessionsKey(accountUserId), sessionId, nowIso()],
    },
  ]);
}

export function useRecentSessions(accountUserId: string | null): {
  sessions: TimelineSession[];
  isLoading: boolean;
} {
  const { data, isLoading } = useLiveQuery<TimelineRow, TimelineSession[]>({
    sql: RECENT_SESSIONS_SQL,
    params: [accountUserId, recentSessionsKey(accountUserId)],
    mapRows: mapTimelineRows,
  });
  return { sessions: data ?? [], isLoading };
}
