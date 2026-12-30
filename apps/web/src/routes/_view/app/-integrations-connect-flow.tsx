import Nango from "@nangohq/frontend";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { jwtDecode } from "jwt-decode";

import { createSession, type SessionResponse } from "@anlg/api-client";
import { createClient } from "@anlg/api-client/client";
import { CircleNotch } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { textActionClassName } from "@/components/controls";
import { env } from "@/env";
import { getAccessToken } from "@/functions/access-token";
import { useMountEffect } from "@/hooks/useMountEffect";
import { captureOperationalError } from "@/lib/error-reporting";
import { useConnectFlow } from "@/lib/integration-connect-flow";
import {
  getConnectionErrorMessage,
  getNangoAuthErrorType,
  shouldReportConnectionAuthError,
} from "@/lib/integration-connection-error";
import {
  isConnectSessionFailed,
  resolveConnectSessionRequest,
  usesHeadlessOAuth,
} from "@/lib/integration-headless-auth";
import { useAnalytics } from "@/providers/posthog";

import {
  IntegrationButton,
  integrationIcon,
  IntegrationPageLayout,
} from "./-integration-ui";
import { getIntegrationDisplay, Route, useSwitchAccount } from "./integration";

export function ConnectFlow({
  account,
}: {
  account: { id: string; email: string };
}) {
  const search = Route.useSearch();
  const navigate = useNavigate();
  const { track } = useAnalytics();
  const isGoogleCalendar = search.integration_id === "google-calendar";
  const isOutlookCalendar = search.integration_id === "outlook";
  const isConnectedCalendar = isGoogleCalendar || isOutlookCalendar;
  const isGoogleContacts = search.integration_id === "google-contacts";
  const showsDataDisclosure = isConnectedCalendar || isGoogleContacts;
  const skipConnectUI = usesHeadlessOAuth(search.integration_id);
  const [flow, send] = useConnectFlow();

  const display = getIntegrationDisplay(search.integration_id);
  const switchAccount = useSwitchAccount();

  const sessionQuery = useQuery({
    queryKey: [
      "nango-connect-session",
      account.id,
      search.integration_id,
      search.action,
      search.connection_id ?? "",
    ],
    queryFn: async ({ client, queryKey }) => {
      const previousSession = client.getQueryData<SessionResponse>(queryKey);
      const sessionRequest = resolveConnectSessionRequest({
        action: search.action as "connect" | "reconnect",
        connectionId: search.connection_id,
        previousSession,
      });
      const token = await getAccessToken();
      if (jwtDecode(token).sub !== account.id) {
        throw new Error("The signed-in account changed. Reload this page.");
      }
      const apiClient = createClient({
        baseUrl: env.VITE_API_URL,
        headers: { Authorization: `Bearer ${token}` },
      });

      const { data, error } = await createSession({
        client: apiClient,
        body: {
          integration_id: search.integration_id,
          ...sessionRequest,
        },
      });
      if (error || !data) {
        throw error ?? new Error("Integration session was not created");
      }
      return data;
    },
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    retry: 1,
  });

  const effectiveMode =
    sessionQuery.data?.mode === "connect" ? "connect" : search.action;

  const connectSessionToken = sessionQuery.data?.token;
  const sessionFailed = isConnectSessionFailed({
    isError: sessionQuery.isError,
    token: connectSessionToken,
  });
  const sessionLoading = sessionQuery.isPending || sessionQuery.isFetching;

  const reportSessionError = () => {
    captureOperationalError(
      sessionQuery.error ?? new Error("Integration session was not created"),
      {
        operation: "integration_connection_session",
        tags: {
          integration: search.integration_id,
          mode: effectiveMode,
        },
      },
    );
    track("integration_connection_failed", {
      integration: search.integration_id,
      mode: effectiveMode,
      flow: search.flow,
      failure_stage: "session",
    });
  };

  const finishWithAuthError = (error: unknown) => {
    const errorType = getNangoAuthErrorType(error);
    const message = getConnectionErrorMessage(
      errorType,
      display.name,
      search.integration_id,
    );
    if (!send({ type: "fail", message })) return;
    if (shouldReportConnectionAuthError(errorType)) {
      captureOperationalError(
        error instanceof Error
          ? error
          : new Error("Integration authorization failed"),
        {
          operation: "integration_connection_authorization",
          tags: {
            integration: search.integration_id,
            mode: effectiveMode,
            error_type: errorType,
          },
        },
      );
    }
    track("integration_connection_failed", {
      integration: search.integration_id,
      mode: effectiveMode,
      flow: search.flow,
      failure_stage: "authorization",
      error_type: errorType,
    });
    void sessionQuery.refetch();
  };

  const finishWithSuccess = () => {
    if (!send({ type: "succeed" })) return;
    track("integration_connection_succeeded", {
      integration: search.integration_id,
      mode: effectiveMode,
      flow: search.flow,
    });
    const callbackSearch =
      search.flow === "desktop"
        ? {
            integration_id: search.integration_id,
            status: "success" as const,
            flow: "desktop" as const,
            scheme: search.scheme,
            callback_port: search.callback_port,
            return_to: search.return_to,
            state: search.state,
          }
        : {
            integration_id: search.integration_id,
            status: "success" as const,
            flow: "web" as const,
            return_to: search.return_to,
          };
    void navigate({
      to: "/callback/integration/",
      search: callbackSearch,
    });
  };

  const startHeadlessAuth = (token: string) => {
    const nango = new Nango({ connectSessionToken: token });
    const auth = nango.auth(search.integration_id, {
      detectClosedAuthWindow: true,
    });

    void auth.then(finishWithSuccess).catch(finishWithAuthError);
    return () => nango.clear();
  };

  const startConnectUI = (token: string) => {
    const nango = new Nango();
    const connect = nango.openConnectUI({
      detectClosedAuthWindow: true,
      onEvent: (event) => {
        if (event.type === "close") {
          if (send({ type: "cancel" })) {
            track("integration_connection_failed", {
              integration: search.integration_id,
              mode: effectiveMode,
              flow: search.flow,
              failure_stage: "cancelled",
            });
          }
        } else if (event.type === "error") {
          finishWithAuthError({ type: event.payload.errorType });
        } else if (event.type === "connect") {
          finishWithSuccess();
        }
      },
    });

    connect.setSessionToken(token);
    return () => connect.close();
  };

  const handleConnect = () => {
    if (sessionLoading) return;
    if (!connectSessionToken) {
      send({ type: "reset" });
      void sessionQuery.refetch();
      return;
    }

    let release = () => {};
    if (!send({ type: "start", release: () => release() })) return;

    track("integration_connection_started", {
      integration: search.integration_id,
      mode: effectiveMode,
      flow: search.flow,
    });
    release = skipConnectUI
      ? startHeadlessAuth(connectSessionToken)
      : startConnectUI(connectSessionToken);
  };

  const isConnecting = flow.status === "connecting";
  const consentProvider = isOutlookCalendar ? "Microsoft" : "Google";

  return (
    <IntegrationPageLayout>
      {sessionFailed && (
        <ReportOnMount
          key={sessionQuery.errorUpdateCount}
          report={reportSessionError}
        />
      )}
      <div className="flex flex-col items-center gap-3">
        <span
          aria-hidden="true"
          className="border-border-subtle bg-surface-subtle flex size-12 items-center justify-center rounded-2xl border"
        >
          {integrationIcon(search.integration_id, 24)}
        </span>
        <h1 className="font-sans text-3xl tracking-tight text-stone-700">
          Connect {display.name}
        </h1>
        <p className="text-neutral-600">
          {isConnecting ? display.connectingHint : display.description}
        </p>
      </div>

      {!isConnecting && flow.status !== "success" && (
        <div className="flex flex-col items-center gap-1">
          <p className="text-sm text-neutral-600">
            Connect {display.name} to the Anarlog account{" "}
            <span className="font-medium text-stone-700">{account.email}</span>
          </p>
          <button
            type="button"
            className={cn([textActionClassName, "underline"])}
            disabled={switchAccount.isPending}
            onClick={() => switchAccount.mutate()}
          >
            Use a different account
          </button>
          {switchAccount.isError && (
            <p className="text-sm text-red-600">
              Could not sign out. Please try again.
            </p>
          )}
        </div>
      )}

      {isConnectedCalendar && !isConnecting && flow.status !== "success" && (
        <ul className="flex list-disc flex-col gap-2 pl-5 text-left text-sm leading-6 text-neutral-600">
          <li>
            Read-only access — Anarlog can’t create, edit, or delete events.
          </li>
          <li>
            Data passes through Nango’s encrypted proxy and stays on your
            device.
          </li>
          <li>
            Event context is only included if you sync, share, or use AI on a
            note.
          </li>
        </ul>
      )}

      {isGoogleContacts && !isConnecting && flow.status !== "success" && (
        <ul className="flex list-disc flex-col gap-2 pl-5 text-left text-sm leading-6 text-neutral-600">
          <li>
            Read-only access — Anarlog can’t create, edit, or delete your Google
            contacts.
          </li>
          <li>
            Names, email addresses, companies, job titles, and photo links are
            used only to fill your contacts in Anarlog.
          </li>
          <li>
            This data passes through our API and Nango, which processes it on
            our behalf. Anarlog saves it only on your device. Photos load
            directly from Google when they’re shown and aren’t saved.
          </li>
          <li>
            We don’t use this data to train AI, sell it, or share it with anyone
            for their own use.
          </li>
        </ul>
      )}

      {!sessionFailed && (flow.status === "idle" || sessionLoading) && (
        <IntegrationButton
          onClick={handleConnect}
          disabled={sessionLoading || !connectSessionToken}
        >
          {sessionLoading && (
            <CircleNotch
              className="size-4 animate-spin text-white"
              aria-hidden="true"
            />
          )}
          {showsDataDisclosure
            ? `Continue to ${consentProvider}`
            : `Connect ${display.name}`}
        </IntegrationButton>
      )}

      {showsDataDisclosure && !isConnecting && flow.status !== "success" && (
        <p className="text-xs text-neutral-500">
          Read our{" "}
          <a className="underline" href="/privacy">
            Privacy Policy
          </a>{" "}
          and{" "}
          <a
            className="underline"
            href={
              isGoogleContacts
                ? "https://docs.anarlog.so/contacts#import-google-contacts"
                : "https://docs.anarlog.so/calendar#manage-or-delete-connected-calendar-data"
            }
          >
            {isGoogleContacts
              ? "Google Contacts instructions"
              : "calendar data instructions"}
          </a>
          .
        </p>
      )}

      {(flow.status === "error" ||
        (sessionFailed && flow.status === "idle")) && (
        <div className="flex flex-col gap-4">
          <p className="text-red-600">
            {flow.status === "error"
              ? flow.message
              : "Something went wrong. Please try again."}
          </p>
          <IntegrationButton
            disabled={sessionQuery.isFetching}
            onClick={handleConnect}
          >
            Try again
          </IntegrationButton>
        </div>
      )}
    </IntegrationPageLayout>
  );
}

function ReportOnMount({ report }: { report: () => void }) {
  useMountEffect(report);
  return null;
}
