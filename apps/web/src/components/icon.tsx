import type { SVGProps } from "react";

export function Icon({
  icon,
  width = "1em",
  height = "1em",
  ...props
}: Omit<SVGProps<SVGSVGElement>, "children" | "dangerouslySetInnerHTML"> & {
  icon: { width: number; height: number; body: string };
}) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox={`0 0 ${icon.width} ${icon.height}`}
      width={width}
      height={height}
      aria-hidden="true"
      {...props}
      dangerouslySetInnerHTML={{ __html: icon.body }}
    />
  );
}
