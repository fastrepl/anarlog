import { realpathSync } from "node:fs";
import { fileURLToPath } from "node:url";

// A release regressed when its crash-free session rate is more than half a point below the
// previous release's, or when its capture-start or summary failures per session are more than
// 1.5 times the previous release's plus one per 100 sessions. Fewer sessions than minSessions on
// either release decides nothing.
export const THRESHOLDS = {
  minSessions: 100,
  crashFreeDrop: 0.005,
  failureRatio: 1.5,
  failureFloor: 0.01,
};

// Sentry operations the desktop app reports when a recording can't start and when a summary fails.
export const FAILURES = {
  capture: "session_start",
  summary: "note_enhancement",
};

const ORG = "fastrepl";
const PROJECT = "anarlog";

export function compare(current, previous, thresholds = THRESHOLDS) {
  if (
    current.sessions < thresholds.minSessions ||
    previous.sessions < thresholds.minSessions
  ) {
    return {
      verdict: "insufficient",
      reasons: [
        `needs ${thresholds.minSessions} sessions on each release, has ${current.sessions} and ${previous.sessions}`,
      ],
    };
  }
  const reasons = [];
  if (current.crashFree < previous.crashFree - thresholds.crashFreeDrop) {
    reasons.push(
      `crash-free sessions fell from ${percent(previous.crashFree)} to ${percent(current.crashFree)}`,
    );
  }
  for (const name of Object.keys(FAILURES)) {
    const rate = current.failures[name] / current.sessions;
    const baseline = previous.failures[name] / previous.sessions;
    if (rate > baseline * thresholds.failureRatio + thresholds.failureFloor) {
      reasons.push(
        `${name} failures rose from ${percent(baseline)} to ${percent(rate)} of sessions`,
      );
    }
  }
  return { verdict: reasons.length ? "regressed" : "healthy", reasons };
}

function percent(value) {
  return `${(value * 100).toFixed(2)}%`;
}

async function sentry(base, path, token) {
  const response = await fetch(`${base}/api/0/${path}`, {
    headers: { Authorization: `Bearer ${token}` },
  });
  if (!response.ok) {
    throw new Error(`Sentry ${path.split("?")[0]} answered ${response.status}`);
  }
  return response.json();
}

// The read-only Sentry token: SENTRY_AUTH_TOKEN when set, otherwise Infisical prod:/anarlog/sentry.
export async function sentryToken(env = process.env) {
  if (env.SENTRY_AUTH_TOKEN) return env.SENTRY_AUTH_TOKEN;
  const url = `https://app.infisical.com/api/v4/secrets/SENTRY_READ_TOKEN?${new URLSearchParams(
    {
      projectId: env.INFISICAL_PROJECT_ID ?? "",
      environment: "prod",
      secretPath: "/anarlog/sentry",
      expandSecretReferences: "false",
    },
  )}`;
  for (let attempt = 1; ; attempt += 1) {
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${env.INFISICAL_TOKEN}` },
    }).catch(() => null);
    const token = response?.ok
      ? (await response.json()).secret?.secretValue
      : null;
    if (token) return token;
    if (attempt === 3) {
      throw new Error(
        "Missing SENTRY_READ_TOKEN in Infisical prod:/anarlog/sentry",
      );
    }
    await new Promise((resolve) => setTimeout(resolve, attempt * 5000));
  }
}

async function sentryProject(token) {
  const organization = await sentry(
    "https://sentry.io",
    `organizations/${ORG}/`,
    token,
  );
  const base = organization.links?.regionUrl ?? "https://sentry.io";
  const project = (await sentry(base, `projects/${ORG}/${PROJECT}/`, token)).id;
  return { base, project };
}

// Distinct users of each desktop release in the last 24 hours, from Sentry's release list.
export function usersByVersion(releases) {
  return releases
    .filter(
      (release) =>
        release.versionInfo?.package === "anarlog-desktop" &&
        /^\d+\.\d+\.\d+$/.test(release.versionInfo.version?.raw ?? ""),
    )
    .map((release) => ({
      version: release.versionInfo.version.raw,
      users: (release.projects ?? []).reduce(
        (sum, project) => sum + (project.healthData?.totalUsers24h ?? 0),
        0,
      ),
    }))
    .filter((release) => release.users > 0);
}

export async function desktopUsers(token) {
  const { base, project } = await sentryProject(token);
  const query = new URLSearchParams({
    project,
    environment: "stable",
    query: "anarlog-desktop@",
    health: "1",
    healthStatsPeriod: "24h",
    summaryStatsPeriod: "24h",
    sort: "users_24h",
    flatten: "1",
    per_page: "100",
  });
  return usersByVersion(
    await sentry(base, `organizations/${ORG}/releases/?${query}`, token),
  );
}

async function measure(base, project, release, start, end, token) {
  const window = new URLSearchParams({
    project,
    environment: "stable",
    start,
    end,
  });
  const sessionQuery = new URLSearchParams(window);
  sessionQuery.append("field", "sum(session)");
  sessionQuery.append("field", "crash_free_rate(session)");
  sessionQuery.set("interval", "1h");
  sessionQuery.set("query", `release:"${release}"`);
  const sessions = await sentry(
    base,
    `organizations/${ORG}/sessions/?${sessionQuery}`,
    token,
  );

  const eventQuery = new URLSearchParams(window);
  eventQuery.set("dataset", "errors");
  for (const field of ["anarlog.operation", "count()"]) {
    eventQuery.append("field", field);
  }
  eventQuery.set(
    "query",
    `release:"${release}" anarlog.operation:[${Object.values(FAILURES).join(",")}]`,
  );
  const events = await sentry(
    base,
    `organizations/${ORG}/events/?${eventQuery}`,
    token,
  );

  // Without groupBy, Sentry answers one group with the release's totals.
  const totals = sessions.groups?.[0]?.totals;
  const count = totals?.["sum(session)"] ?? 0;
  const crashFree = totals?.["crash_free_rate(session)"];
  if (
    !Array.isArray(events.data) ||
    (count > 0 && typeof crashFree !== "number")
  ) {
    throw new Error(`Sentry returned incomplete health data for ${release}`);
  }
  return {
    sessions: count,
    crashFree: crashFree ?? 1,
    failures: Object.fromEntries(
      Object.entries(FAILURES).map(([name, operation]) => [
        name,
        events.data
          .filter((row) => row["anarlog.operation"] === operation)
          .reduce((sum, row) => sum + row["count()"], 0),
      ]),
    ),
  };
}

// The release since it was published, against the previous release over the week before that.
export async function health({ version, previous, published, now, token }) {
  const { base, project } = await sentryProject(token);
  const weekBefore = new Date(Date.parse(published) - 7 * 24 * 3600 * 1000);
  return {
    current: await measure(
      base,
      project,
      `anarlog-desktop@${version}`,
      published,
      now,
      token,
    ),
    previous: await measure(
      base,
      project,
      `anarlog-desktop@${previous}`,
      weekBefore.toISOString(),
      published,
      token,
    ),
  };
}

async function main() {
  const [version, previous, published] = process.argv.slice(2);
  if (!version || !previous || !published) {
    throw new Error(
      "Usage: node scripts/desktop-release-watch.mjs <version> <previous> <published-at>, with SENTRY_AUTH_TOKEN or INFISICAL_TOKEN and INFISICAL_PROJECT_ID",
    );
  }
  const metrics = await health({
    version,
    previous,
    published,
    now: new Date().toISOString(),
    token: await sentryToken(),
  });
  console.log(
    JSON.stringify({
      ...compare(metrics.current, metrics.previous),
      ...metrics,
    }),
  );
}

if (
  process.argv[1] &&
  realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))
) {
  main().catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
