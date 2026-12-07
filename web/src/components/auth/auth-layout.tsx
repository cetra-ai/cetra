import type { ReactNode } from "react";
import { CetraMark } from "@/components/brand/cetra-mark";
import { ThemeToggle } from "@/components/theme-toggle";
import { PRODUCT_NAME } from "@/product";

export function AuthLayout({
  title,
  description,
  children,
  footer,
  width = "narrow",
}: {
  title: string;
  description?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
  width?: "narrow" | "wide";
}) {
  return (
    <div className="flex min-h-dvh flex-col bg-sidebar text-sidebar-foreground">
      <header className="flex h-[40px] shrink-0 items-center justify-between px-3">
        <span className="inline-flex items-center gap-1.5 font-medium">
          <CetraMark />
          {PRODUCT_NAME}
        </span>
        <ThemeToggle />
      </header>
      <main
        className={`mx-auto flex w-full flex-1 flex-col justify-center gap-6 px-4 py-10 ${
          width === "wide" ? "max-w-5xl" : "max-w-sm"
        }`}
      >
        <div className="flex flex-col gap-5 rounded-xl border bg-card p-6 text-card-foreground card-elevated">
          <div className="flex flex-col gap-1">
            <CetraMark className="mb-1 size-6" />
            <h1 className="text-heading font-medium">{title}</h1>
            {description ? (
              <div className="text-body text-muted-foreground">{description}</div>
            ) : null}
          </div>
          {children}
          {footer ? <div className="flex flex-col gap-1 text-body">{footer}</div> : null}
        </div>
      </main>
    </div>
  );
}
