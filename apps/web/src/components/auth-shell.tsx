import { buttonVariants } from "@anlg/ui/components/ui/button";
import { cn } from "@anlg/utils";

export const authPrimaryButtonClassName = cn([
  buttonVariants({ size: "lg" }),
  "h-auto min-h-11 w-full py-2 whitespace-normal",
]);

export const authSecondaryButtonClassName = cn([
  buttonVariants({ variant: "outline", size: "lg" }),
  "h-auto min-h-11 w-full py-2 whitespace-normal",
]);

export const authNoticeClassName =
  "border-border-subtle bg-surface-subtle rounded-2xl border p-4 text-center";

export function AuthShell({
  title,
  description,
  showEyebrow = true,
  showMarketing = true,
  children,
}: {
  title: string;
  description?: string;
  showEyebrow?: boolean;
  showMarketing?: boolean;
  children: React.ReactNode;
}) {
  return (
    <main className="bg-surface text-fg min-h-screen">
      <div className="mx-auto flex min-h-screen w-full max-w-[1180px] flex-col px-5 sm:px-8">
        <div
          className={cn([
            "grid flex-1 items-center gap-12 py-10 lg:gap-20 lg:py-16",
            showMarketing && "md:grid-cols-[minmax(0,1fr)_minmax(360px,440px)]",
          ])}
        >
          {showMarketing && (
            <section className="hidden md:block">
              <p className="text-base leading-snug font-medium tracking-tight text-[#756b5d]">
                Stay present. Keep the notes.
              </p>
              <h2 className="mt-4 max-w-[540px] text-4xl leading-[1.06] font-semibold tracking-[-0.03em] text-balance lg:text-5xl">
                AI notepad for{" "}
                <mark className="bg-[#fff0b3] px-1 text-[#181613]">
                  private meetings.
                </mark>
              </h2>
            </section>
          )}

          <section className="border-border-subtle bg-surface mx-auto w-full max-w-[440px] overflow-hidden rounded-3xl border shadow-[0_24px_80px_rgba(24,22,19,0.10)]">
            <header className="border-border-subtle border-b px-6 py-7 sm:px-8 sm:py-8">
              {showEyebrow && (
                <p className="text-sm leading-snug font-medium tracking-tight text-[#756b5d]">
                  Private by default
                </p>
              )}
              <h1
                className={cn([
                  "text-2xl leading-tight font-semibold tracking-tight text-[#181613]",
                  showEyebrow && "mt-3",
                  !showEyebrow && "text-center",
                ])}
              >
                {title}
              </h1>
              {description && (
                <p className="mt-3 text-sm leading-6 text-[#756b5d]">
                  {description}
                </p>
              )}
            </header>

            <div className="p-6 sm:p-8">{children}</div>
          </section>
        </div>
      </div>
    </main>
  );
}
