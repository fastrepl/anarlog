import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { captureOperationalError } from "@/lib/error-reporting";
import {
  readOnboardingProgress,
  saveOnboardingProgress,
} from "@/onboarding/progress";

const queryKey = ["onboarding-progress"];

export function useOnboarding() {
  const client = useQueryClient();
  const progress = useQuery({
    queryKey,
    queryFn: readOnboardingProgress,
    retry: 2,
    retryDelay: 250,
    staleTime: Infinity,
  });
  const save = useMutation({
    mutationFn: saveOnboardingProgress,
    onMutate: async (next) => {
      await client.cancelQueries({ queryKey });
      client.setQueryData(queryKey, next);
    },
    onError: (error) =>
      captureOperationalError(error, {
        operation: "onboarding_progress_write",
        level: "warning",
      }),
  });

  return {
    loading: progress.isPending,
    pending: Boolean(progress.data),
    microphoneSkipped: progress.data === "microphone_skipped",
    begin: () => save.mutate("started"),
    skipMicrophone: () => save.mutate("microphone_skipped"),
    complete: () => save.mutate(null),
  };
}
