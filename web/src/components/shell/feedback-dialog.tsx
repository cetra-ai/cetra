import { useQuery } from "@tanstack/react-query";
import { useParams, useRouterState } from "@tanstack/react-router";
import { Bug, CheckCircle2, ExternalLink, Lightbulb, Mail, MessageSquare } from "lucide-react";
import { type FormEvent, type KeyboardEvent, useState } from "react";
import { authConfigQuery } from "@/api/auth";
import { $api } from "@/api/client";
import type { Schema } from "@/api/types";
import { FormError } from "@/components/form/form-error";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/cn";
import { APP_VERSION } from "@/product";

type Category = Schema<"ProductFeedbackCategory">;

const CATEGORIES: { value: Category; label: string; icon: typeof Bug }[] = [
  { value: "bug", label: "Bug", icon: Bug },
  { value: "idea", label: "Idea", icon: Lightbulb },
  { value: "other", label: "Other", icon: MessageSquare },
];

const GITHUB_BUG_URL = `https://github.com/cetra-ai/cetra/issues/new?template=bug_report.yml&version=${encodeURIComponent(APP_VERSION)}`;
const GITHUB_IDEAS_URL = "https://github.com/cetra-ai/cetra/discussions/new?category=ideas";
const CONTACT_FEEDBACK_URL = "https://cetra.sh/contact/?topic=feedback";

const MAX_CHARS = 4000;

/**
 * In-app product feedback dialog.
 *
 * When `auth/config` reports `feedback_enabled: true` (cetra Cloud or self-hosted with
 * `CETRA_FEEDBACK_EMAIL`), renders an inline form that posts to `POST /api/v1/product-feedback`.
 * Otherwise (default self-hosted: zero phone-home) renders outbound links to GitHub and cetra.sh.
 */
export function FeedbackDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const config = useQuery(authConfigQuery);
  const me = $api.useQuery("get", "/api/auth/me");
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const params = useParams({ strict: false });
  const org = typeof params.org === "string" ? params.org : undefined;

  const [category, setCategory] = useState<Category>("idea");
  const [message, setMessage] = useState("");
  const [sent, setSent] = useState(false);

  const submit = $api.useMutation("post", "/api/v1/product-feedback", {
    onSuccess: () => {
      setSent(true);
      setMessage("");
    },
  });

  function handleOpenChange(next: boolean) {
    if (!next) {
      setSent(false);
      submit.reset();
    }
    onOpenChange(next);
  }

  function send() {
    const trimmed = message.trim();
    if (!trimmed || submit.isPending) {
      return;
    }
    submit.mutate({
      body: {
        category,
        message: trimmed,
        ...(org !== undefined ? { org } : {}),
        ...(pathname.startsWith("/") ? { page: pathname } : {}),
      },
    });
  }

  function handleSubmit(event: FormEvent) {
    event.preventDefault();
    send();
  }

  function handleKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
      event.preventDefault();
      send();
    }
  }

  const enabled = config.data?.feedback_enabled === true;
  const senderEmail = me.data?.user.email;
  const errorMessage = submit.error
    ? submit.error.status === 429
      ? "You've sent a few notes recently. Please try again in a few minutes."
      : (submit.error.detail ?? "Could not send feedback. Please try again.")
    : undefined;

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>Send feedback</DialogTitle>
          <DialogDescription>
            {enabled
              ? "Tell us what broke, felt confusing, or what you want to see next."
              : "Report a bug, request a feature, or reach the cetra team."}
          </DialogDescription>
        </DialogHeader>

        {!enabled ? (
          <div className="flex flex-col gap-2">
            <FeedbackLink
              href={GITHUB_BUG_URL}
              icon={Bug}
              title="Report a bug"
              description="Open a bug report on GitHub Issues"
            />
            <FeedbackLink
              href={GITHUB_IDEAS_URL}
              icon={Lightbulb}
              title="Request a feature"
              description="Share ideas in GitHub Discussions"
            />
            <FeedbackLink
              href={CONTACT_FEEDBACK_URL}
              icon={Mail}
              title="Send private feedback"
              description="Contact the cetra team via cetra.sh/contact"
            />
          </div>
        ) : sent ? (
          <div className="flex flex-col items-start gap-3 py-2">
            <div className="flex items-center gap-2 text-ui font-medium text-foreground">
              <CheckCircle2 className="size-5 shrink-0 text-primary" aria-hidden="true" />
              <span>Thanks for the feedback.</span>
            </div>
            <p className="text-body text-muted-foreground">
              We read every note and will reply to {senderEmail ?? "your email"} if we need more
              context.
            </p>
            <DialogFooter className="w-full pt-2">
              <Button type="button" onClick={() => handleOpenChange(false)}>
                Close
              </Button>
            </DialogFooter>
          </div>
        ) : (
          <form onSubmit={handleSubmit} className="flex flex-col gap-4">
            <fieldset className="grid grid-cols-3 gap-2">
              <legend className="sr-only">Feedback category</legend>
              {CATEGORIES.map((option) => {
                const Icon = option.icon;
                const active = category === option.value;
                return (
                  <button
                    key={option.value}
                    type="button"
                    aria-pressed={active}
                    onClick={() => setCategory(option.value)}
                    className={cn(
                      "flex items-center justify-center gap-1.5 rounded-md border px-3 py-2 text-body font-medium transition-colors",
                      active
                        ? "border-primary/60 bg-primary/10 text-foreground"
                        : "border-border bg-background text-muted-foreground hover:bg-muted/50 hover:text-foreground",
                    )}
                  >
                    <Icon className="size-3.5 shrink-0" aria-hidden="true" />
                    <span>{option.label}</span>
                  </button>
                );
              })}
            </fieldset>

            <div className="flex flex-col gap-1.5">
              <Textarea
                aria-label="Feedback message"
                placeholder="What broke, felt confusing, or would make cetra better?"
                rows={4}
                maxLength={MAX_CHARS}
                value={message}
                onChange={(event) => setMessage(event.target.value)}
                onKeyDown={handleKeyDown}
                autoFocus
              />
              <p className="text-caption text-muted-foreground">
                {senderEmail
                  ? `Sent with your email (${senderEmail}) and current page. Never includes trace payloads.`
                  : "Sent with your account email and current page. Never includes trace payloads."}
              </p>
            </div>

            <FormError message={errorMessage} />

            <div className="flex flex-wrap items-center justify-between gap-3">
              <div className="flex items-center gap-3 text-caption text-muted-foreground">
                <a
                  href={GITHUB_BUG_URL}
                  target="_blank"
                  rel="noreferrer"
                  className="inline-flex items-center gap-1 hover:text-foreground"
                >
                  GitHub Issues
                  <ExternalLink className="size-3" aria-hidden="true" />
                </a>
                <a
                  href={GITHUB_IDEAS_URL}
                  target="_blank"
                  rel="noreferrer"
                  className="inline-flex items-center gap-1 hover:text-foreground"
                >
                  Discussions
                  <ExternalLink className="size-3" aria-hidden="true" />
                </a>
              </div>
              <Button type="submit" disabled={message.trim().length === 0 || submit.isPending}>
                {submit.isPending ? "Sending…" : "Send feedback"}
              </Button>
            </div>
          </form>
        )}
      </DialogContent>
    </Dialog>
  );
}

function FeedbackLink({
  href,
  icon: Icon,
  title,
  description,
}: {
  href: string;
  icon: typeof Bug;
  title: string;
  description: string;
}) {
  return (
    <a
      href={href}
      target="_blank"
      rel="noreferrer"
      className="flex items-center gap-3 rounded-lg border border-border bg-card px-3.5 py-3 text-left transition-colors hover:border-primary/40 hover:bg-muted/40"
    >
      <Icon className="size-4 shrink-0 text-primary" aria-hidden="true" />
      <span className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="text-body font-medium text-foreground">{title}</span>
        <span className="text-caption text-muted-foreground">{description}</span>
      </span>
      <ExternalLink className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
    </a>
  );
}
