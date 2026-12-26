import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";

import { Globe, XLogo } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { authNoticeClassName } from "@/components/auth-shell";
import { fieldClassName } from "@/components/controls";
import { Icon } from "@/components/icon";
import { updateUserEmail } from "@/functions/auth";
import { getSupabaseBrowserClient } from "@/functions/supabase";
import { logosLinkedinIcon } from "@/lib/icons/app";

import { accountSessionQueryKey, useAccountSession } from "./-account-session";
import {
  accountCardClassName,
  accountPillPrimaryClassName,
  accountPillSecondaryClassName,
} from "./-account-ui";

export function ProfileInfoSection({ email }: { email?: string }) {
  const [isEditing, setIsEditing] = useState(false);
  const [newEmail, setNewEmail] = useState("");
  const [successMessage, setSuccessMessage] = useState<string | null>(null);
  const [isEditingDetails, setIsEditingDetails] = useState(false);
  const [draftName, setDraftName] = useState("");
  const [draftLinkedin, setDraftLinkedin] = useState("");
  const [draftX, setDraftX] = useState("");
  const [draftWebsite, setDraftWebsite] = useState("");
  const [websiteError, setWebsiteError] = useState<string | null>(null);
  const { data: accountSession } = useAccountSession();
  const queryClient = useQueryClient();
  const profile = accountSession?.profile;

  const updateDetailsMutation = useMutation({
    mutationFn: async (details: {
      fullName: string | null;
      linkedinUrl: string | null;
      xHandle: string | null;
      websiteUrl: string | null;
    }) => {
      const supabase = getSupabaseBrowserClient();
      const { error } = await supabase.auth.updateUser({
        data: {
          full_name: details.fullName,
          linkedin_url: details.linkedinUrl,
          x_handle: details.xHandle,
          website_url: details.websiteUrl,
        },
      });
      if (error) {
        throw new Error(error.message);
      }
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: accountSessionQueryKey });
      setIsEditingDetails(false);
    },
  });

  const startEditingDetails = () => {
    setDraftName(profile?.fullName ?? "");
    setDraftLinkedin(profile?.linkedinUrl ?? "");
    setDraftX(profile?.xHandle ?? "");
    setDraftWebsite(profile?.websiteUrl ?? "");
    setWebsiteError(null);
    updateDetailsMutation.reset();
    setIsEditingDetails(true);
  };

  const handleDetailsSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    const websiteUrl = normalizeWebsiteUrl(draftWebsite);
    if (draftWebsite.trim() && websiteUrl === null) {
      setWebsiteError("Please enter a valid website URL");
      return;
    }
    setWebsiteError(null);
    updateDetailsMutation.mutate({
      fullName: draftName.trim() || null,
      linkedinUrl: normalizeLinkedinUrl(draftLinkedin),
      xHandle: normalizeXHandle(draftX),
      websiteUrl,
    });
  };

  const updateEmailMutation = useMutation({
    mutationFn: async (email: string) => {
      const res = await updateUserEmail({ data: { email } });
      if ("error" in res && res.error) {
        throw new Error(res.error);
      }
      return res;
    },
    onSuccess: (data) => {
      if ("message" in data && data.message) {
        setSuccessMessage(data.message);
      }
      setIsEditing(false);
      setNewEmail("");
    },
  });

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (newEmail && newEmail !== email) {
      updateEmailMutation.mutate(newEmail);
    }
  };

  const handleCancel = () => {
    setIsEditing(false);
    setNewEmail("");
    updateEmailMutation.reset();
  };

  return (
    <div className="flex flex-col gap-14">
      <div className={cn([accountCardClassName, "p-6 sm:p-8"])}>
        <div className="flex flex-col gap-4">
          <div
            className={cn([
              "flex flex-col gap-3 md:flex-row md:justify-between",
              isEditing ? "md:items-start" : "md:items-center",
            ])}
          >
            <span className="text-color-muted text-sm font-medium">Email</span>
            {isEditing ? (
              <form
                onSubmit={handleSubmit}
                className="flex w-full flex-col gap-3 md:max-w-[420px]"
              >
                <input
                  type="email"
                  value={newEmail}
                  onChange={(e) => setNewEmail(e.target.value)}
                  placeholder={email || "Enter new email"}
                  className={fieldClassName}
                  autoFocus
                />
                {updateEmailMutation.isError && (
                  <p className="text-sm text-red-600">
                    {updateEmailMutation.error?.message ||
                      "Failed to update email"}
                  </p>
                )}
                <div className="flex justify-start gap-2 md:justify-end">
                  <button
                    type="submit"
                    disabled={
                      updateEmailMutation.isPending ||
                      !newEmail ||
                      newEmail === email
                    }
                    className={accountPillPrimaryClassName}
                  >
                    {updateEmailMutation.isPending ? "Saving..." : "Save"}
                  </button>
                  <button
                    type="button"
                    onClick={handleCancel}
                    disabled={updateEmailMutation.isPending}
                    className={accountPillSecondaryClassName}
                  >
                    Cancel
                  </button>
                </div>
              </form>
            ) : (
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-color text-base">
                  {email || "Not available"}
                </span>
                <button
                  onClick={() => {
                    setIsEditing(true);
                    setSuccessMessage(null);
                  }}
                  className={accountPillSecondaryClassName}
                >
                  Change
                </button>
              </div>
            )}
          </div>

          {successMessage && (
            <div className={authNoticeClassName}>
              <p className="text-color-muted text-sm font-medium">
                {successMessage}
              </p>
            </div>
          )}

          {accountSession?.createdAt && (
            <div className="border-color-subtle flex flex-col gap-3 border-t pt-4 md:flex-row md:items-center md:justify-between">
              <span className="text-color-muted text-sm font-medium">
                Member since
              </span>
              <span className="text-color text-base">
                {new Date(accountSession.createdAt).toLocaleDateString(
                  "en-US",
                  {
                    month: "long",
                    year: "numeric",
                  },
                )}
              </span>
            </div>
          )}
        </div>
      </div>

      <section aria-labelledby="additional-profile-heading">
        <h3
          id="additional-profile-heading"
          className="text-brand-dark text-2xl leading-tight font-semibold tracking-tight"
        >
          Additional profile
        </h3>
        <div className={cn([accountCardClassName, "mt-6 p-6 sm:p-8"])}>
          <div className="flex flex-col gap-4">
            {isEditingDetails ? (
              <form
                onSubmit={handleDetailsSubmit}
                className="flex flex-col gap-4"
              >
                <DetailsField
                  label="Full name"
                  value={draftName}
                  onChange={setDraftName}
                  placeholder="Ada Lovelace"
                />
                <DetailsField
                  label="LinkedIn"
                  value={draftLinkedin}
                  onChange={setDraftLinkedin}
                  placeholder="linkedin.com/in/your-name"
                />
                <DetailsField
                  label="X"
                  value={draftX}
                  onChange={setDraftX}
                  placeholder="@yourhandle"
                />
                <DetailsField
                  label="Website"
                  value={draftWebsite}
                  onChange={setDraftWebsite}
                  placeholder="yourdomain.com"
                  error={websiteError}
                />
                {updateDetailsMutation.isError && (
                  <p className="text-sm text-red-600">
                    {updateDetailsMutation.error?.message ||
                      "Failed to update profile"}
                  </p>
                )}
                <div className="flex justify-start gap-2 md:justify-end">
                  <button
                    type="submit"
                    disabled={updateDetailsMutation.isPending}
                    className={accountPillPrimaryClassName}
                  >
                    {updateDetailsMutation.isPending ? "Saving..." : "Save"}
                  </button>
                  <button
                    type="button"
                    onClick={() => setIsEditingDetails(false)}
                    disabled={updateDetailsMutation.isPending}
                    className={accountPillSecondaryClassName}
                  >
                    Cancel
                  </button>
                </div>
              </form>
            ) : (
              <>
                <div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
                  <span className="text-color-muted text-sm font-medium">
                    Full name
                  </span>
                  <div className="flex flex-wrap items-center gap-3">
                    <span className="text-color text-base">
                      {profile?.fullName || "Not set"}
                    </span>
                    <button
                      onClick={startEditingDetails}
                      className={accountPillSecondaryClassName}
                    >
                      Edit
                    </button>
                  </div>
                </div>
                <div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
                  <span className="text-color-muted flex items-center gap-2 text-sm font-medium">
                    <Icon icon={logosLinkedinIcon} width="16" height="16" />
                    LinkedIn
                  </span>
                  {profile?.linkedinUrl ? (
                    <a
                      href={profile.linkedinUrl}
                      target="_blank"
                      rel="noreferrer"
                      className="text-color text-base underline decoration-[var(--color-border)] underline-offset-4"
                    >
                      {profile.linkedinUrl.replace(/^https?:\/\/(www\.)?/, "")}
                    </a>
                  ) : (
                    <span className="text-color-muted text-base">Not set</span>
                  )}
                </div>
                <div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
                  <span className="text-color-muted flex items-center gap-2 text-sm font-medium">
                    <XLogo size={16} />X
                  </span>
                  {profile?.xHandle ? (
                    <a
                      href={`https://x.com/${profile.xHandle}`}
                      target="_blank"
                      rel="noreferrer"
                      className="text-color text-base underline decoration-[var(--color-border)] underline-offset-4"
                    >
                      @{profile.xHandle}
                    </a>
                  ) : (
                    <span className="text-color-muted text-base">Not set</span>
                  )}
                </div>
                <div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
                  <span className="text-color-muted flex items-center gap-2 text-sm font-medium">
                    <Globe size={16} />
                    Website
                  </span>
                  {profile?.websiteUrl ? (
                    <a
                      href={profile.websiteUrl}
                      target="_blank"
                      rel="noreferrer"
                      className="text-color text-base underline decoration-[var(--color-border)] underline-offset-4"
                    >
                      {profile.websiteUrl.replace(/^https?:\/\/(www\.)?/, "")}
                    </a>
                  ) : (
                    <span className="text-color-muted text-base">Not set</span>
                  )}
                </div>
              </>
            )}
          </div>
        </div>
      </section>
    </div>
  );
}

function DetailsField({
  label,
  value,
  onChange,
  placeholder,
  error,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  placeholder: string;
  error?: string | null;
}) {
  return (
    <label className="flex flex-col gap-2 md:flex-row md:items-center md:justify-between">
      <span className="text-color-muted text-sm font-medium">{label}</span>
      <div className="flex w-full flex-col gap-1 md:max-w-[420px]">
        <input
          type="text"
          value={value}
          onChange={(e) => onChange(e.target.value)}
          placeholder={placeholder}
          className={fieldClassName}
          aria-invalid={error ? "true" : undefined}
          aria-errormessage={error || undefined}
        />
        {error && <p className="text-sm text-red-600">{error}</p>}
      </div>
    </label>
  );
}

function normalizeLinkedinUrl(input: string): string | null {
  const trimmed = input.trim();
  if (!trimmed) {
    return null;
  }
  const bare = trimmed
    .replace(/^https?:\/\//i, "")
    .replace(/^www\./i, "")
    .replace(/\/+$/, "");
  if (/^linkedin\.com\//i.test(bare)) {
    return `https://www.${bare}`;
  }
  const handle = bare.replace(/^@/, "");
  return `https://www.linkedin.com/in/${handle}`;
}

function normalizeXHandle(input: string): string | null {
  const trimmed = input.trim();
  if (!trimmed) {
    return null;
  }
  const handle = trimmed
    .replace(/^(https?:\/\/)?(www\.)?(x\.com|twitter\.com)\//i, "")
    .replace(/^@/, "")
    .replace(/\/+$/, "");
  return handle || null;
}

function normalizeWebsiteUrl(input: string): string | null {
  const trimmed = input.trim();
  if (!trimmed) {
    return null;
  }
  let url = trimmed.replace(/^@/, "").replace(/\/+$/, "");
  if (!/^https?:\/\//i.test(url)) {
    url = `https://${url}`;
  }
  try {
    new URL(url);
    return url;
  } catch {
    return null;
  }
}
