import { Link } from "@tanstack/react-router";
import ReactMarkdown, {
  type Components,
  defaultUrlTransform,
  type ExtraProps,
} from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import remarkGfm from "remark-gfm";
import { markdownComponents } from "@/components/payload/markdown";
import { Button, buttonVariants } from "@/components/ui/button";
import { cn } from "@/lib/cn";

const LINK_CLASS = "text-primary underline underline-offset-2";

/** The markdown tree's element and child node types, as react-markdown hands them to components. */
type Element = NonNullable<ExtraProps["node"]>;
type ElementContent = Element["children"][number];

/** Whether `s` has a backslash, whitespace or a control character. */
function hasUnsafeChar(s: string): boolean {
  return /[\\\s]/.test(s) || [...s].some((c) => c.charCodeAt(0) < 0x20 || c.charCodeAt(0) === 0x7f);
}

/**
 * The in-app path of a same-origin `href` that starts with one `/`, or `undefined`. A backslash,
 * whitespace or control character is refused in the raw href and in its percent-decoded path,
 * since a browser may read `/\\host` or `/%09/host` as another host (D-AS-7). The decoded query
 * may hold spaces (a filter): it cannot change the host.
 */
function appPath(href: string): string | undefined {
  if (!href.startsWith("/") || href.startsWith("//") || hasUnsafeChar(href)) {
    return undefined;
  }
  try {
    const pathEnd = href.search(/[?#]/);
    if (hasUnsafeChar(decodeURIComponent(pathEnd === -1 ? href : href.slice(0, pathEnd)))) {
      return undefined;
    }
    const url = new URL(href, window.location.origin);
    if (url.origin !== window.location.origin) {
      return undefined;
    }
    return url.pathname + url.search + url.hash;
  } catch {
    return undefined;
  }
}

/** The absolute web or mail link, when `href` starts with its scheme and parses, or `undefined`. */
function externalHref(href: string): string | undefined {
  if (!/^(https?:|mailto:)/i.test(href)) {
    return undefined;
  }
  try {
    new URL(href);
    return href;
  } catch {
    return undefined;
  }
}

/** The scheme of a link that asks the assistant its text as a follow-up question. */
const ASK = "ask:";

/** The question an `ask:` link asks, or `undefined` for any other link or an empty question. */
function askQuestion(href: string | undefined): string | undefined {
  if (href === undefined || !href.startsWith(ASK)) {
    return undefined;
  }
  let question: string;
  try {
    question = decodeURIComponent(href.slice(ASK.length));
  } catch {
    question = href.slice(ASK.length);
  }
  question = question.trim();
  return question === "" ? undefined : question;
}

/** `ask:` links are kept as they are; every other URL goes through react-markdown's own check. */
function urlTransform(url: string): string {
  return url.startsWith(ASK) ? url : defaultUrlTransform(url);
}

/** The text of a hast node and its descendants. */
function textOf(node: ElementContent | Element): string {
  if (node.type === "text") {
    return node.value;
  }
  if (node.type === "element") {
    return node.children.map(textOf).join("");
  }
  return "";
}

/** The children of `node` that are not whitespace, nor link separators (`·`, `|`, `,`). */
function meaningful(node: Element): ElementContent[] {
  return node.children.filter(
    (child) => !(child.type === "text" && /^[\s·|,]*$/.test(child.value)),
  );
}

/** A link of an actions row: an app path that opens a page, or an `ask:` question. */
type Action = { label: string } & ({ path: string } | { question: string });

/** The actions of a paragraph made only of app-path and `ask:` links, or `undefined`. */
function actionsOf(node: Element | undefined): Action[] | undefined {
  if (node === undefined) {
    return undefined;
  }
  const parts = meaningful(node);
  if (parts.length === 0) {
    return undefined;
  }
  const actions: Action[] = [];
  for (const part of parts) {
    if (part.type !== "element" || part.tagName !== "a") {
      return undefined;
    }
    const href = typeof part.properties.href === "string" ? part.properties.href : undefined;
    const label = textOf(part).trim();
    const question = askQuestion(href);
    const path = href === undefined ? undefined : appPath(href);
    if (question !== undefined) {
      actions.push({ label, question });
    } else if (path !== undefined) {
      actions.push({ label, path });
    } else {
      return undefined;
    }
  }
  return actions;
}

/** Whether `node` is the answer's first paragraph and is all in bold: the answer's headline. */
function isHeadline(node: Element | undefined): boolean {
  if (node === undefined || node.position?.start.line !== 1) {
    return false;
  }
  const parts = meaningful(node);
  return parts.length === 1 && parts[0]?.type === "element" && parts[0].tagName === "strong";
}

/** How a value moved in a metrics block. */
type Tone = "better" | "worse" | "flat";

type Metric = { label: string; before: string; after: string; tone: Tone };

/**
 * The lines of a `metrics` block, `label | before | after | tone` with `better`, `worse` or
 * `flat` last, or `undefined` when a line does not read so (the block is then shown as code).
 */
export function parseMetrics(text: string): Metric[] | undefined {
  const lines = text.split("\n").filter((line) => line.trim() !== "");
  if (lines.length === 0) {
    return undefined;
  }
  const metrics: Metric[] = [];
  for (const line of lines) {
    const cells = line.split("|").map((cell) => cell.trim());
    const [label, before, after, tone] = cells;
    if (
      cells.length !== 4 ||
      !label ||
      !before ||
      !after ||
      (tone !== "better" && tone !== "worse" && tone !== "flat")
    ) {
      return undefined;
    }
    metrics.push({ label, before, after, tone });
  }
  return metrics;
}

const TONE_CLASS: Record<Tone, string> = {
  better: "text-status-ok",
  worse: "text-status-error",
  flat: "text-muted-foreground",
};

function MetricTiles({ metrics }: { metrics: Metric[] }) {
  return (
    <ul
      aria-label="Metrics"
      className="my-2 grid grid-cols-[repeat(auto-fit,minmax(9rem,1fr))] gap-1.5"
    >
      {metrics.map((metric) => (
        <li key={metric.label} className="rounded-md border bg-surface px-2.5 py-1.5">
          <p className="text-caption text-muted-foreground">{metric.label}</p>
          <p className="font-mono text-body">
            <span className="text-muted-foreground">{metric.before}</span>
            <span aria-hidden="true" className="mx-1 text-muted-foreground">
              →
            </span>
            <span className="sr-only"> to </span>
            <span className={cn("font-medium", TONE_CLASS[metric.tone])}>{metric.after}</span>
          </p>
        </li>
      ))}
    </ul>
  );
}

/** The language of the fenced block in a `pre`, from its `code` child's `language-…` class. */
function fenceLanguage(node: Element | undefined): string | undefined {
  const code = node?.children.find(
    (child): child is Element => child.type === "element" && child.tagName === "code",
  );
  const classes = code?.properties.className;
  const list = Array.isArray(classes) ? classes : [];
  const found = list.find((name) => typeof name === "string" && name.startsWith("language-"));
  return typeof found === "string" ? found.slice("language-".length) : undefined;
}

/** App paths open in the same tab; other web and mail links show their URL (D-AS-7). */
function answerComponents(onAsk: ((question: string) => void) | undefined): Components {
  return {
    ...markdownComponents,
    p: ({ node, children }) => {
      const actions = actionsOf(node);
      if (actions !== undefined) {
        return <Actions actions={actions} onAsk={onAsk} />;
      }
      if (isHeadline(node)) {
        return (
          <p className="my-1.5 text-[0.95rem] font-semibold leading-snug first:mt-0">{children}</p>
        );
      }
      return (
        <p className="my-1.5 text-body leading-relaxed text-foreground/90 first:mt-0 last:mb-0">
          {children}
        </p>
      );
    },
    pre: ({ node, children }) => {
      if (fenceLanguage(node) === "metrics" && node !== undefined) {
        const metrics = parseMetrics(textOf(node));
        if (metrics !== undefined) {
          return <MetricTiles metrics={metrics} />;
        }
      }
      const Pre = markdownComponents.pre;
      return Pre === undefined || typeof Pre === "string" ? (
        <pre>{children}</pre>
      ) : (
        <Pre node={node}>{children}</Pre>
      );
    },
    blockquote: ({ children }) => (
      <blockquote className="my-2 rounded-r-md border-l-2 border-status-warn bg-status-warn/8 px-3 py-1.5 text-foreground/90 first:mt-0 last:mb-0 [&>p]:my-0">
        {children}
      </blockquote>
    ),
    a: ({ href, children }) => {
      const question = askQuestion(href);
      if (question !== undefined) {
        return (
          <button
            type="button"
            disabled={onAsk === undefined}
            onClick={() => onAsk?.(question)}
            className={cn(
              LINK_CLASS,
              "enabled:cursor-pointer disabled:no-underline disabled:opacity-60",
            )}
          >
            {children}
          </button>
        );
      }
      const path = href === undefined ? undefined : appPath(href);
      if (path !== undefined) {
        return (
          <Link to={path} className={LINK_CLASS}>
            {children}
          </Link>
        );
      }
      const external = href === undefined ? undefined : externalHref(href);
      if (external !== undefined) {
        return (
          <>
            <a href={external} target="_blank" rel="noopener noreferrer" className={LINK_CLASS}>
              {children}
            </a>{" "}
            (<span className="text-muted-foreground">{external}</span>)
          </>
        );
      }
      return <>{children}</>;
    },
  };
}

/** The answer's next steps as buttons: the first is the primary one. */
function Actions({
  actions,
  onAsk,
}: {
  actions: Action[];
  onAsk: ((question: string) => void) | undefined;
}) {
  return (
    <div className="my-2 flex flex-wrap gap-1.5 first:mt-0 last:mb-0">
      {actions.map((action, index) => {
        const variant = index === 0 ? "default" : "outline";
        if ("path" in action) {
          return (
            <Link
              key={action.label}
              to={action.path}
              className={cn(buttonVariants({ variant, size: "sm" }))}
            >
              {action.label}
            </Link>
          );
        }
        return (
          <Button
            key={action.label}
            type="button"
            variant={variant}
            size="sm"
            disabled={onAsk === undefined}
            className="enabled:cursor-pointer"
            onClick={() => onAsk?.(action.question)}
          >
            {action.label}
          </Button>
        );
      })}
    </div>
  );
}

/**
 * An assistant answer as Markdown. Images are dropped, and raw HTML is shown as text, since there
 * is no rehype-raw. Re-rendered with the growing text while a turn streams. A bold first paragraph
 * is the headline, a `metrics` block shows tiles, a blockquote is a callout, and a paragraph of
 * only app-path and `ask:` links shows buttons; `onAsk` sends an `ask:` question (none: disabled).
 */
export function AnswerMarkdown({
  text,
  onAsk,
}: {
  text: string;
  onAsk?: (question: string) => void;
}) {
  return (
    <div className="min-w-0 break-words">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[rehypeHighlight]}
        disallowedElements={["img"]}
        unwrapDisallowed
        urlTransform={urlTransform}
        components={answerComponents(onAsk)}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
