import { type SVGProps, useId } from "react";

export function Icon({
  icon,
  width = "1em",
  height = "1em",
  ...props
}: Omit<SVGProps<SVGSVGElement>, "children" | "dangerouslySetInnerHTML"> & {
  icon: { width: number; height: number; body: string };
}) {
  // SVG ids are global to the document. Prefix them per instance so a copy of
  // a logo never paints with another copy's gradients.
  const prefix = useId().replace(/[^\w-]/g, "");
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox={`0 0 ${icon.width} ${icon.height}`}
      width={width}
      height={height}
      aria-hidden="true"
      {...props}
      dangerouslySetInnerHTML={{
        __html: icon.body.replace(/(id="|#)(SVG\w+)/g, `$1${prefix}$2`),
      }}
    />
  );
}
