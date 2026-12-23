import { Slot } from "@radix-ui/react-slot";
import { cva, type VariantProps } from "class-variance-authority";
import * as React from "react";

import { squircleFocusVisibleClassName } from "@anlg/ui/lib/squircle";
import { cn } from "@anlg/utils";

const buttonVariants = cva(
  cn([
    squircleFocusVisibleClassName,
    "inline-flex cursor-pointer items-center justify-center gap-2 rounded-full text-sm font-medium whitespace-nowrap transition-all disabled:pointer-events-none disabled:cursor-not-allowed disabled:opacity-50 [&_svg]:pointer-events-none [&_svg]:shrink-0",
  ]),
  {
    variants: {
      variant: {
        default: "bg-fg text-surface hover:bg-fg/90 shadow-xs",
        destructive: "text-surface bg-red-700 shadow-xs hover:bg-red-700/90",
        outline:
          "border-border-subtle bg-surface text-fg hover:bg-surface-subtle border shadow-xs",
        secondary:
          "bg-surface-subtle text-fg hover:bg-surface-subtle/80 shadow-xs",
        ghost: "text-fg hover:bg-surface-subtle",
        link: "text-fg underline-offset-4 hover:underline",
      },
      size: {
        default: "h-9 px-4 py-2",
        sm: "h-7 px-3 text-xs",
        lg: "h-10 px-8",
        icon: "size-7",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  },
);

export interface ButtonProps
  extends
    React.ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof buttonVariants> {
  asChild?: boolean;
}

const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant, size, asChild = false, ...props }, ref) => {
    const Comp = asChild ? Slot : "button";
    return (
      <Comp
        className={cn([buttonVariants({ variant, size, className })])}
        {...props}
        ref={ref}
      />
    );
  },
);
Button.displayName = "Button";

export { Button, buttonVariants };
