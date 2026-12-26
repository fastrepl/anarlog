import { executeTransaction, useLiveQuery } from "@/db";
import { nowIso } from "@/lib/ids";

import {
  mapSearchSuggestionRows,
  recentSessionsKey,
  REMEMBER_RECENT_SESSION_SQL,
  SEARCH_SUGGESTIONS_SQL,
} from "./recent-sessions-query";
import type { TimelineRow } from "./timeline-model";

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

export function useSearchSuggestions(accountUserId: string | null) {
  return useLiveQuery<
    TimelineRow & { recent: number },
    ReturnType<typeof mapSearchSuggestionRows>
  >({
    sql: SEARCH_SUGGESTIONS_SQL,
    params: [accountUserId, recentSessionsKey(accountUserId)],
    mapRows: mapSearchSuggestionRows,
  });
}
