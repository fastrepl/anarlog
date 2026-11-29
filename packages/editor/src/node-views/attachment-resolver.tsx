import { createContext, useContext } from "react";

export type AttachmentResolution = {
  path: string;
  src: string;
};

export type AttachmentResolver = (
  attachmentId: string,
) => AttachmentResolution | null;

export type AttachmentOpener = (path: string) => void | Promise<void>;

export const AttachmentResolverContext =
  createContext<AttachmentResolver | null>(null);
export const AttachmentOpenerContext = createContext<AttachmentOpener | null>(
  null,
);
export const AttachmentEditingContext = createContext(true);

export function useAttachmentResolver() {
  return useContext(AttachmentResolverContext);
}

export function useAttachmentOpener() {
  return useContext(AttachmentOpenerContext);
}

export function useAttachmentEditingEnabled() {
  return useContext(AttachmentEditingContext);
}
