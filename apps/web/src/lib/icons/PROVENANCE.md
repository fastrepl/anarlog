# Bundled icons

The icon data in `index.ts` and `app.ts` is copied unmodified from the Iconify icon set files. For each icon we copied the SVG `body` and its `width` and `height`; aliases resolve to their parent icon. We bundle them so pages never request icon data from api.iconify.design at runtime.

| Field     | Value                                                                                                                       |
| --------- | --------------------------------------------------------------------------------------------------------------------------- |
| Upstream  | https://github.com/iconify/icon-sets                                                                                        |
| Revision  | `57cb0e3173ca6bde52b55d3cc97cf1473fda374e`                                                                                  |
| How used  | Copied, unmodified. `Icon` (`apps/web/src/components/icon.tsx`) prefixes the SVG ids per instance when it renders an icon.  |
| Delivered | In the web app's JavaScript bundle. The minifier strips comments, so `thesvgColorAttio` carries the thesvg MIT notice in its `license` field, which ships with the icon in the same chunk. |

| Upstream file            | Original project                                | Copyright holder          | License                                   | Icons                                                                                                                                                                                                                  | File      |
| ------------------------ | ----------------------------------------------- | ------------------------- | ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------- |
| `json/simple-icons.json` | https://github.com/simple-icons/simple-icons    | Simple Icons Collaborators | CC0-1.0                                   | android, apple, github, linux, windows (also used for `windows11`, its alias)                                                                                                                                          | index.ts  |
| `json/simple-icons.json` | https://github.com/simple-icons/simple-icons    | Simple Icons Collaborators | CC0-1.0                                   | cisco, fathom                                                                                                                                                                                                          | app.ts    |
| `json/logos.json`        | https://github.com/gilbarbara/logos             | Gil Barbara               | CC0-1.0                                   | close, github-icon, google-calendar, google-drive, google-icon, google-meet, hubspot, linear-icon, linkedin-icon, microsoft-icon, microsoft-teams, notion-icon, pipedrive, salesforce, slack-icon, zoom-icon | app.ts    |
| `json/thesvg-color.json` | https://github.com/glincker/thesvg              | thesvg.org                | MIT ([LICENSE-thesvg](LICENSE-thesvg), from `888443e6a9da718e0e13b3b11b3e667462d8cda0`) | attio                                                                                                                                                                         | app.ts    |

The logos are trademarks of their owners and identify their products only. CC0 material needs no notice; the thesvg MIT notice ships in the bundle as described above.

To add an icon, copy its entry from the same set file (or record a new revision here) instead of loading it from Iconify at runtime.
