import { getCanonicalUrl } from "./seo.ts";

export const localizedLandings = [
  { lang: "de", label: "Deutsch", path: "/de/" },
  { lang: "fr", label: "Français", path: "/fr/" },
  { lang: "nl", label: "Nederlands", path: "/nl/" },
  { lang: "ja", label: "日本語", path: "/ja/" },
] as const;

export const landingLanguages = [
  { lang: "en", label: "English", path: "/" },
  ...localizedLandings,
] as const;

export const landingAlternates = [
  ...landingLanguages.map(({ lang, path }) => ({
    rel: "alternate",
    hrefLang: lang,
    href: getCanonicalUrl(path),
  })),
  { rel: "alternate", hrefLang: "x-default", href: getCanonicalUrl() },
];

export function documentLanguage(pathname: string) {
  return landingLanguages.find(({ path }) => path === pathname)?.lang ?? "en";
}
