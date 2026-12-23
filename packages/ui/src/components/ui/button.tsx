import { Slot } from "@radix-ui/react-slot";
import { cva, type VariantProps } from "class-variance-authority";
import * as React from "react";

import { squircleFocusVisibleClassName } from "@anlg/ui/lib/squircle";
import { cn } from "@anlg/utils";

const variants = cva(
  cn([
    squircleFocusVisibleClassName,
    "inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-full font-sans text-sm font-medium whitespace-nowrap",
    "transition-[background-color,border-color,color,opacity] active:transform-[translateY(1px)]",
    "disabled:pointer-events-none disabled:opacity-50",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0",
  ]),
  {
    variants: {
      variant: {
        default: "bg-fg text-surface hover:bg-fg/80",
        destructive: "text-surface bg-red-700 hover:bg-red-700/90",
        "destructive-outline":
          "bg-surface border border-red-200 text-red-700 hover:bg-red-50",
        outline:
          "border-border-subtle bg-surface text-fg hover:bg-surface-subtle border",
        secondary: "bg-surface-subtle text-fg hover:bg-border-subtle",
        ghost: "text-brand-dark hover:bg-surface-subtle hover:text-fg",
        link: "text-fg underline-offset-4 hover:underline",
      },
      size: {
        default: "h-9 px-4",
        sm: "h-7 px-3 text-xs",
        lg: "h-11 px-5",
        hero: "h-12 px-6 sm:h-14 sm:px-8 sm:text-base",
        icon: "size-9",
        "icon-sm": "size-7",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  },
);

function buttonVariants(props?: Parameters<typeof variants>[0]) {
  return cn([variants(props)]);
}

export interface ButtonProps
  extends
    React.ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof variants> {
  asChild?: boolean;
}

const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant, size, asChild = false, ...props }, ref) => {
    const Comp = asChild ? Slot : "button";
    return (
      <Comp
        className={buttonVariants({ variant, size, className })}
        {...props}
        ref={ref}
      />
    );
  },
);
Button.displayName = "Button";

export { Button, buttonVariants };
