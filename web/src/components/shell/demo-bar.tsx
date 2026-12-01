import { ArrowRight } from "lucide-react";

export const SIGNUP_URL = "https://app.cetra.sh/signup";

/** The compact demo pill in the top bar in the website's demo build (`vite build --mode demo`). */
export function DemoBar() {
  return (
    <div
      role="status"
      title="You're exploring a demo with sample data."
      className="inline-flex h-6 shrink-0 items-center gap-1.5 rounded-full border [border-color:color-mix(in_oklab,var(--primary)_var(--tone-border),transparent)] bg-primary/10 px-2.5 text-caption text-foreground dark:text-primary"
    >
      <span aria-hidden="true" className="size-1.5 rounded-full bg-primary" />
      <span className="font-medium">Demo</span>
      <span className="sr-only">: You&apos;re exploring a demo with sample data.</span>
      <span aria-hidden="true" className="opacity-50">
        ·
      </span>
      <a
        href={SIGNUP_URL}
        target="_blank"
        rel="noopener noreferrer"
        className="focus-ring inline-flex items-center gap-0.5 rounded-sm font-medium hover:underline"
      >
        Start free
        <ArrowRight aria-hidden="true" className="size-3" />
      </a>
    </div>
  );
}
