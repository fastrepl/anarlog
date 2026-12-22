import { FolderPickerSheet } from "@/components/folder-picker-sheet";
import { RenameNoteSheet } from "@/components/rename-note-sheet";
import type { TimelineSession } from "@/data/timeline";

export type SessionSheet = {
  kind: "rename" | "folder";
  session: TimelineSession;
} | null;

export function SessionActionSheets({
  sheet,
  onClose,
}: {
  sheet: SessionSheet;
  onClose: (kind: "rename" | "folder") => void;
}) {
  return (
    <>
      <FolderPickerSheet
        sessionId={sheet?.kind === "folder" ? sheet.session.id : ""}
        visible={sheet?.kind === "folder"}
        onClose={() => onClose("folder")}
      />
      {sheet?.kind === "rename" && (
        <RenameNoteSheet
          key={sheet.session.id}
          session={sheet.session}
          onClose={() => onClose("rename")}
        />
      )}
    </>
  );
}
