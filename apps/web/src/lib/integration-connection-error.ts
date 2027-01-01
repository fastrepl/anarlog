export function getNangoAuthErrorType(error: unknown) {
  if (
    error &&
    typeof error === "object" &&
    "type" in error &&
    typeof error.type === "string"
  ) {
    return error.type;
  }
  return "unknown_error";
}

export function shouldReportConnectionAuthError(errorType: string) {
  return errorType !== "window_closed";
}

const GOOGLE_PRODUCTS: Record<string, string> = {
  "google-calendar": "Calendar",
  "google-contacts": "Contacts",
};

export function getConnectionErrorMessage(
  errorType: string,
  providerName: string,
  integrationId?: string,
) {
  const googleProduct = GOOGLE_PRODUCTS[integrationId ?? ""];
  if (errorType === "blocked_by_browser") {
    return `Your browser blocked the ${providerName} sign-in window. Allow pop-ups for Anarlog and try again.`;
  }
  if (errorType === "window_closed") {
    if (googleProduct) {
      return `The Google sign-in window closed before ${googleProduct} connected. If Google showed "This app is blocked", that is Google's verification gate, not Anarlog. Email team@fastrepl.com if you need access.`;
    }
    return `The ${providerName} sign-in window closed before the connection finished. Please try again.`;
  }
  if (errorType === "resource_capped") {
    return "This integration has reached its connection limit. Contact support to connect another account.";
  }
  if (googleProduct) {
    return `Google rejected the ${googleProduct} connection. If you saw "This app is blocked", Google is still verifying Anarlog. Email team@fastrepl.com if you need access.`;
  }
  return `${providerName} rejected the connection. Please try again or contact support if it keeps happening.`;
}
