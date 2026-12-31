import { Link } from "@tanstack/react-router";

import {
  MARKETING_PLAN_TIERS,
  type MarketingPlanData,
  type MarketingPlanPrice,
  type PlanFeature,
  PlanFeatureList,
} from "@anlg/pricing";
import { CaretDown } from "@anlg/ui/components/icons";
import { buttonVariants } from "@anlg/ui/components/ui/button";
import { cn } from "@anlg/utils";

export function PricingSection({
  compareLink = false,
  headingLevel: Heading = "h2",
}: {
  compareLink?: boolean;
  headingLevel?: "h1" | "h2";
}) {
  return (
    <section id="pricing" className="pt-24 pb-8 md:pt-28 md:pb-10">
      <div>
        <Heading className="text-color text-2xl leading-tight tracking-wide md:text-4xl">
          Simple pricing
        </Heading>
        <p className="mx-auto mt-6 max-w-2xl text-lg leading-8 text-[#4f4940]">
          Start local for free, add cloud features and collaboration with Pro,
          and get organization-wide controls with Enterprise.
        </p>
      </div>

      <div className="relative left-1/2 mt-8 grid w-[100cqw] max-w-[1380px] -translate-x-1/2 grid-cols-1 gap-4 px-5 text-left md:grid-cols-2 md:px-8 lg:grid-cols-3">
        {MARKETING_PLAN_TIERS.map((plan) => (
          <PricingCard key={plan.id} plan={plan} />
        ))}
      </div>

      {compareLink ? (
        <div className="mt-8">
          <Link
            to="/pricing/"
            className="text-fg-secondary hover:text-fg text-sm underline decoration-current underline-offset-4 transition-colors"
          >
            Compare with other AI notetakers
          </Link>
        </div>
      ) : null}
    </section>
  );
}

function PricingCard({ plan }: { plan: MarketingPlanData }) {
  const visibleFeatures = plan.features.filter((feature) => feature.included);

  return (
    <article
      className={cn([
        "surface border-color-subtle flex min-h-[32rem] flex-col rounded-3xl border p-6 shadow-sm transition-colors [corner-shape:squircle]",
        plan.popular
          ? "border-color-bright ring-fg/10 shadow-lg ring-1"
          : "hover:shadow-md",
      ])}
    >
      <div className="flex items-start">
        <h3 className="text-xl leading-tight font-semibold tracking-tight text-[#181613]">
          {plan.name}
        </h3>
      </div>

      <p className="text-color-secondary mt-4 min-h-[4.5rem] text-sm leading-6">
        {plan.description}
      </p>

      <div className="mt-5 min-h-[4rem]">
        <PlanPrice price={plan.price} />
      </div>

      <div className="mt-5">
        {plan.id === "pro" ? (
          <ProFeatures features={visibleFeatures} />
        ) : (
          <PlanFeatureList features={visibleFeatures} dense />
        )}
      </div>

      <div className="mt-auto pt-6">
        <Link
          to={plan.id === "enterprise" ? "/enterprise/" : "/download/"}
          className={buttonVariants({
            variant: plan.popular ? "default" : "secondary",
            size: "lg",
            className: "w-full",
          })}
        >
          {getPlanActionLabel(plan)}
        </Link>
      </div>
    </article>
  );
}

function ProFeatures({ features }: { features: PlanFeature[] }) {
  const groups: Record<string, PlanFeature[]> = {
    "AI & dictation": [],
    "Sync & sharing": [],
    Team: [],
  };
  const included = [];
  for (const feature of features) {
    switch (feature.label) {
      case "Everything in Free":
        included.push(feature);
        break;
      case "Cloud sync (unlimited devices)":
      case "End-to-end encryption (E2EE)":
      case "Share individual notes":
      case "Integrations and personal automations":
      case "Folder sharing with access controls":
        groups["Sync & sharing"].push(feature);
        break;
      case "Shared workspaces and notes":
      case "Members, roles, and invitations":
      case "Centralized per-seat billing":
      case "Shared team folders":
      case "Shared team templates":
      case "Shared team automations":
        groups.Team.push(feature);
        break;
      default:
        groups["AI & dictation"].push(feature);
    }
  }

  return (
    <div className="space-y-3">
      <PlanFeatureList features={included} dense />
      <div className="border-color-subtle divide-y divide-[var(--color-border-subtle)] border-y">
        {Object.entries(groups).map(([title, items], index) => (
          <details
            key={title}
            name="pro-features"
            open={index === 0}
            className="group"
          >
            <summary
              className="text-fg flex cursor-pointer scroll-mt-14 items-center justify-between py-3 text-sm font-medium xl:scroll-mt-0 [&::-webkit-details-marker]:hidden"
              onClick={({ currentTarget }) =>
                requestAnimationFrame(() =>
                  currentTarget.scrollIntoView({ block: "nearest" }),
                )
              }
            >
              {title}
              <CaretDown
                aria-hidden="true"
                size={14}
                className="transition-transform group-open:rotate-180"
              />
            </summary>
            <div className="pb-3">
              <PlanFeatureList features={items} dense />
            </div>
          </details>
        ))}
      </div>
    </div>
  );
}

function PlanPrice({ price }: { price: MarketingPlanPrice }) {
  if (price.kind === "custom") {
    return (
      <div className="flex flex-col gap-1">
        <span className="text-color text-4xl leading-none font-semibold">
          Custom
        </span>
        <span className="text-color-muted text-sm">Founder-led rollout</span>
      </div>
    );
  }

  if (price.kind === "free") {
    return (
      <div className="flex items-baseline gap-2">
        <span className="text-color text-4xl leading-none font-semibold">
          $0
        </span>
        <span className="text-color-muted text-sm">/month</span>
      </div>
    );
  }

  const unit = price.billingUnit === "person" ? "/person" : "";

  return (
    <div className="flex flex-col gap-1">
      <div className="flex flex-wrap items-baseline gap-x-2 gap-y-1">
        <span className="text-color text-4xl leading-none font-semibold">
          ${price.monthly}
        </span>
        <span className="text-color-muted text-sm">{unit}/month</span>
      </div>
      {price.yearly != null ? (
        <span className="text-color-muted text-sm">
          or ${price.yearly}
          {unit}/year
        </span>
      ) : null}
    </div>
  );
}

function getPlanActionLabel(plan: MarketingPlanData) {
  switch (plan.id) {
    case "free":
      return "Download for free";
    case "pro":
      return "Try Pro free for 30 days";
    case "enterprise":
      return "Talk to sales";
  }
}
