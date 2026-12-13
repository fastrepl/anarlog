export type PlanTier = "free" | "pro";
export type MarketingPlanTier = PlanTier | "enterprise";
export type PlanFeature = {
  label: string;
  included: boolean;
  tooltip?: string;
  availability?: "comingSoon";
};

export type MarketingPlanPrice =
  | { kind: "free" }
  | {
      kind: "fixed";
      monthly: number;
      yearly: number | null;
      billingUnit?: "person";
    }
  | { kind: "custom" };

export interface MarketingPlanData {
  id: MarketingPlanTier;
  name: string;
  price: MarketingPlanPrice;
  description: string;
  popular?: boolean;
  features: PlanFeature[];
}

export const MARKETING_PLAN_TIERS: MarketingPlanData[] = [
  {
    id: "free",
    name: "Free",
    price: { kind: "free" },
    description:
      "Private, local meeting notes with on-device models or your own API keys.",
    features: [
      { label: "Unlimited on-device transcription", included: true },
      { label: "Local recordings and audio player", included: true },
      { label: "Bring your own keys for STT and AI", included: true },
      { label: "Notes, folders, and community templates", included: true },
      { label: "Chat and exports", included: true },
      {
        label: "Local API, CLI, MCP, and webhooks",
        included: true,
      },
      { label: "Manual Speaker Labeling", included: true },
    ],
  },
  {
    id: "pro",
    name: "Pro",
    price: {
      kind: "fixed",
      monthly: 14,
      yearly: 140,
      billingUnit: "person",
    },
    description:
      "Hosted transcription, AI, dictation, sync, and collaboration for individuals and teams.",
    popular: true,
    features: [
      { label: "Everything in Free", included: true },
      {
        label: "Scheduled auto-recording and joining",
        included: true,
      },
      { label: "Create and edit custom templates", included: true },
      {
        label: "Advanced AI context and web research",
        included: true,
        tooltip:
          "Discover related meetings, retrieve recurring meeting history, and read folder reference files in chat.",
      },
      {
        label: "System-wide dictation",
        included: true,
        tooltip:
          "Use a configurable shortcut to turn speech into text in other desktop apps on macOS, Windows, and Linux.",
      },
      { label: "Cloud Transcription", included: true },
      { label: "Cloud LLM", included: true },
      { label: "Better Speaker Identification", included: true },
      {
        label: "Cloud sync (unlimited devices)",
        included: true,
      },
      { label: "End-to-end encryption (E2EE)", included: true },
      {
        label: "Share individual notes",
        included: true,
        tooltip:
          "Share with specific people or create a revocable public link.",
      },
      {
        label: "Integrations and personal automations",
        included: true,
        tooltip:
          "Run follow-up work automatically when a meeting ends — post a recap, update a page, or create issues.",
      },
      {
        label: "Folder sharing with access controls",
        included: true,
      },
      { label: "Custom dictionaries and summary formats", included: true },
      { label: "Shared workspaces and notes", included: true },
      { label: "Members, roles, and invitations", included: true },
      { label: "Centralized per-seat billing", included: true },
      {
        label: "Shared team folders",
        included: true,
      },
      {
        label: "Shared team templates",
        included: true,
      },
      {
        label: "Shared team automations",
        included: true,
      },
    ],
  },
  {
    id: "enterprise",
    name: "Enterprise",
    price: { kind: "custom" },
    description:
      "Organization-wide security, policy, and deployment controls with a founder-led rollout.",
    features: [
      { label: "Everything in Pro", included: true },
      { label: "Domain SSO and SCIM", included: true },
      { label: "Sharing, retention, and consent policies", included: true },
      { label: "Usage and audit visibility", included: true },
      { label: "Custom workspace subdomain", included: true },
      { label: "Customer-hosted capture and data plane", included: true },
      { label: "Founder-led security review and rollout", included: true },
    ],
  },
];

export type BillingPeriod = "monthly" | "yearly";

export function getFixedPlanPrice(
  tier: MarketingPlanTier,
): { monthly: number; yearly: number | null } | null {
  const price = MARKETING_PLAN_TIERS.find((plan) => plan.id === tier)?.price;
  if (price?.kind !== "fixed") {
    return null;
  }
  return { monthly: price.monthly, yearly: price.yearly };
}
