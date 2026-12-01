import type { ReactNode } from "react";
import { TopBar } from "@/components/shell/top-bar";
import { TopBarSlotProvider } from "@/components/shell/top-bar-slot";

/** Full-height page with the top bar. Children fill the rest and scroll themselves. */
export function TopBarLayout({ children }: { children: ReactNode }) {
  return (
    <TopBarSlotProvider>
      <div className="flex h-dvh flex-col overflow-hidden bg-sidebar text-sidebar-foreground">
        <TopBar />
        <div className="flex min-h-0 flex-1 flex-col bg-background text-foreground">{children}</div>
      </div>
    </TopBarSlotProvider>
  );
}
