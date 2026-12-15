export function signInRedirectSearch(
  pathname: string,
  search: Record<string, unknown>,
) {
  const query = new URLSearchParams(
    search as Record<string, string>,
  ).toString();
  return {
    flow: "web" as const,
    redirect: pathname + (query ? `?${query}` : ""),
    ...(search.client === "ios" ? { client: "ios" as const } : {}),
  };
}
