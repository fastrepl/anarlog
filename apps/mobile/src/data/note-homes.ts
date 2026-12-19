import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { requestMobileAttachmentUploads } from "@/attachment-sync/upload-runner";
import { useAuth } from "@/auth/context";
import {
  listNoteHomes,
  moveSessionHome,
  sessionNoteHome,
  setNoteHomeDefault,
} from "@/db";

export type { NoteHome } from "@/db";

export function useShowNoteHomes(): boolean {
  const auth = useAuth();
  return Boolean(auth.session) && !auth.bypass && auth.billing.isPro;
}

export function useNoteHomes(enabled: boolean) {
  return useQuery({
    queryKey: ["note-homes"],
    queryFn: listNoteHomes,
    enabled,
  });
}

export function useSessionNoteHome(sessionId: string, enabled: boolean) {
  return useQuery({
    queryKey: ["note-homes", "session", sessionId],
    queryFn: () => sessionNoteHome(sessionId),
    enabled,
  });
}

export function useSetNoteHomeDefault() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (workspaceId: string) => setNoteHomeDefault(workspaceId),
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: ["note-homes"] }),
  });
}

export function useMoveSessionHome(sessionId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (workspaceId: string) =>
      moveSessionHome(sessionId, workspaceId),
    onSuccess: (result) => {
      if (result === "moved") requestMobileAttachmentUploads();
    },
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: ["note-homes"] }),
  });
}
