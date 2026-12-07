import { z } from "zod";

const HIGH_INTENT_PREFIXES = [
  "/pricing",
  "/security",
  "/enterprise",
  "/eu",
  "/privacy",
  "/download",
];
const HIGH_INTENT_BLOG_POST = /^\/blog\/[^/]*(granola|self-?host)[^/]*$/i;

const text = (max: number) => z.string().trim().min(1).max(max);

const companyVisitSchema = z.object({
  company: z.object({
    name: text(200),
    domain: text(253).optional(),
    industry: text(200).optional(),
    employee_range: text(50).optional(),
    country: text(100).optional(),
  }),
  pages: z.array(text(2048)).min(1).max(200),
});

const payloadSchema = z.union([
  z.object({ visits: z.array(companyVisitSchema).min(1).max(50) }),
  companyVisitSchema.transform((visit) => ({ visits: [visit] })),
]);

export type CompanyVisit = z.infer<typeof companyVisitSchema>;

export function highIntentPath(page: string) {
  let pathname: string;
  try {
    pathname = new URL(page, "https://anarlog.so").pathname;
  } catch {
    return null;
  }
  pathname = pathname.replace(/\/+$/, "") || "/";
  const matches =
    HIGH_INTENT_PREFIXES.some(
      (prefix) => pathname === prefix || pathname.startsWith(`${prefix}/`),
    ) || HIGH_INTENT_BLOG_POST.test(pathname);
  return matches ? pathname : null;
}

export function parseCompanyVisits(body: unknown): CompanyVisit[] | null {
  const parsed = payloadSchema.safeParse(body);
  return parsed.success ? parsed.data.visits : null;
}

function escapeSlack(value: string) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

export function buildCompanyVisitAlert(visits: CompanyVisit[]) {
  const blocks = visits.flatMap(({ company, pages }) => {
    const matched = [
      ...new Set(pages.map(highIntentPath).filter((path) => path !== null)),
    ];
    if (matched.length === 0) return [];

    const heading = `*${escapeSlack(company.name)}*${company.domain ? ` (${escapeSlack(company.domain)})` : ""} viewed high-intent pages`;
    const details = [
      company.industry && `Industry: ${company.industry}`,
      company.employee_range && `Size: ${company.employee_range}`,
      company.country && `Country: ${company.country}`,
    ].filter((detail) => typeof detail === "string");

    return [
      [
        heading,
        ...matched.map((path) => `• ${escapeSlack(path)}`),
        ...(details.length > 0 ? [escapeSlack(details.join(" · "))] : []),
      ].join("\n"),
    ];
  });

  return blocks.length > 0
    ? { companies: blocks.length, text: blocks.join("\n\n") }
    : null;
}

export async function handleCompanyVisitWebhook(
  request: Request,
  environment: {
    VISITOR_ALERTS_ENABLED?: string;
    VISITOR_ID_WEBHOOK_SECRET?: string;
    SLACK_VISITOR_ALERT_WEBHOOK_URL?: string;
  } = {
    VISITOR_ALERTS_ENABLED: process.env.VISITOR_ALERTS_ENABLED,
    VISITOR_ID_WEBHOOK_SECRET: process.env.VISITOR_ID_WEBHOOK_SECRET,
    SLACK_VISITOR_ALERT_WEBHOOK_URL:
      process.env.SLACK_VISITOR_ALERT_WEBHOOK_URL,
  },
  fetchImpl: typeof fetch = fetch,
) {
  const headers = { "cache-control": "no-store" };
  const secret = environment.VISITOR_ID_WEBHOOK_SECRET;
  const slackUrl = environment.SLACK_VISITOR_ALERT_WEBHOOK_URL;
  if (environment.VISITOR_ALERTS_ENABLED !== "true" || !secret || !slackUrl) {
    return new Response("Not found", { status: 404, headers });
  }
  if (request.headers.get("authorization") !== `Bearer ${secret}`) {
    return new Response("Unauthorized", { status: 401, headers });
  }

  const visits = parseCompanyVisits(await request.json().catch(() => null));
  if (!visits) {
    return new Response("Invalid payload", { status: 400, headers });
  }

  const alert = buildCompanyVisitAlert(visits);
  if (!alert) {
    return Response.json({ alerted: 0 }, { headers });
  }

  const response = await fetchImpl(slackUrl, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text: alert.text }),
  });
  if (!response.ok) {
    return new Response("Slack delivery failed", { status: 502, headers });
  }
  return Response.json({ alerted: alert.companies }, { headers });
}
