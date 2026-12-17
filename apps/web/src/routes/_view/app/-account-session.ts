import { useQuery } from "@tanstack/react-query";
import { jwtDecode } from "jwt-decode";

import { deriveBillingInfo, type SupabaseJwtPayload } from "@anlg/supabase";

import { getSupabaseBrowserClient } from "@/functions/supabase";

export const accountSessionQueryKey = ["account-session"];

export function useAccountSession() {
  return useQuery({
    queryKey: accountSessionQueryKey,
    enabled: typeof window !== "undefined",
    queryFn: async () => {
      const supabase = getSupabaseBrowserClient();
      const { data } = await supabase.auth.getSession();
      const session = data.session;
      if (!session) {
        return null;
      }

      const metadata: Record<string, unknown> =
        session.user.user_metadata ?? {};
      const metadataString = (key: string) => {
        const value = metadata[key];
        return typeof value === "string" && value.trim() ? value.trim() : null;
      };

      return {
        userId: session.user.id,
        billing: deriveBillingInfo(
          jwtDecode<SupabaseJwtPayload>(session.access_token),
        ),
        createdAt: session.user.created_at ?? null,
        email: session.user.email ?? null,
        profile: {
          fullName:
            "full_name" in metadata
              ? metadataString("full_name")
              : metadataString("name"),
          linkedinUrl: metadataString("linkedin_url"),
          xHandle: metadataString("x_handle"),
          websiteUrl: metadataString("website_url"),
        },
      };
    },
  });
}
