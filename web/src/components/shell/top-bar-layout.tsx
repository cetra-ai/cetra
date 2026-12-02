import type { ReactNode } from "react";
import { TopBar } from "@/components/shell/top-bar";
import { TopBarSlotProvider } from "@/components/shell/top-bar-slot";

/** Full-height page with the top bar. Children fill the rest and scroll themselves. */
export function TopBarLayout({ children }: { children: ReactNode }) {
  return (
    <TopBarSlotProvider>
      <div className="flex h-dvh flex-col overflow-hidden bg-sidebar md:bg-[color-mix(in_oklch,var(--sidebar),var(--foreground)_4.5%)] md:p-2.5 dark:md:bg-[color-mix(in_oklch,var(--sidebar)_40%,var(--background)_60%)]">
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-sidebar text-sidebar-foreground md:rounded-xl md:border md:border-border md:shadow-sm dark:md:border-white/10 dark:md:shadow-[0_16px_48px_rgb(0_0_0_/_0.45)]">
          <TopBar />
          <div className="flex min-h-0 flex-1 flex-col bg-background text-foreground">
            {children}
          </div>
        </div>
      </div>
    </TopBarSlotProvider>
  );
}
