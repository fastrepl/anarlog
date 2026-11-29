import { commands as openerCommands } from "@anlg/plugin-opener2";

export async function openEditorLink(href: string) {
  await openerCommands.openUrl(href, null);
}

export async function openEditorAttachment(path: string) {
  if (path.startsWith("https://")) {
    await openerCommands.openUrl(path, null);
  } else {
    await openerCommands.openPath(path, null);
  }
}
