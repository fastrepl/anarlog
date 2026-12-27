import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { captureOperationalError } from "@/lib/error-reporting";
import {
  beginOnboarding,
  completeOnboarding,
  isOnboardingPending,
} from "@/onboarding/progress";

const queryKey = ["onboarding-pending"];

export function useOnboarding() {
  const client = useQueryClient();
  const progress = useQuery({
    queryKey,
    queryFn: isOnboardingPending,
    retry: false,
    staleTime: Infinity,
  });
  const save = useMutation({
    mutationFn: (pending: boolean) =>
      pending ? beginOnboarding() : completeOnboarding(),
    onMutate: (pending) => client.setQueryData(queryKey, pending),
    onError: (error) =>
      captureOperationalError(error, {
        operation: "onboarding_progress_write",
        level: "warning",
      }),
  });

  return {
    loading: progress.isPending,
    pending: progress.data ?? false,
    begin: () => save.mutate(true),
    complete: () => save.mutate(false),
  };
}
