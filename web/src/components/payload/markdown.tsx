import { isValidElement, type ReactNode } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import remarkGfm from "remark-gfm";
import { CopyButton } from "@/components/copy-button";
import { cn } from "@/lib/cn";

/**
 * GitHub-flavoured Markdown with highlighted code. Raw HTML is never parsed: there is no
 * rehype-raw, so HTML in the text is shown as text. Code without a language is not guessed.
 */
export function Markdown({ text }: { text: string }) {
  return (
    <div className="min-w-0 max-w-full break-words">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[rehypeHighlight]}
        components={markdownComponents}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}

export const markdownComponents: Components = {
  h1: ({ children }) => (
    <h1 className="mt-3 mb-1.5 text-heading font-semibold first:mt-0 last:mb-0">{children}</h1>
  ),
  h2: ({ children }) => (
    <h2 className="mt-3 mb-1.5 text-title font-semibold first:mt-0 last:mb-0">{children}</h2>
  ),
  h3: ({ children }) => (
    <h3 className="mt-2 mb-1 text-ui font-semibold first:mt-0 last:mb-0">{children}</h3>
  ),
  h4: ({ children }) => (
    <h4 className="mt-2 mb-1 text-ui font-semibold first:mt-0 last:mb-0">{children}</h4>
  ),
  h5: ({ children }) => (
    <h5 className="mt-2 mb-1 text-ui font-semibold first:mt-0 last:mb-0">{children}</h5>
  ),
  h6: ({ children }) => (
    <h6 className="mt-2 mb-1 text-ui font-semibold first:mt-0 last:mb-0">{children}</h6>
  ),
  p: ({ children }) => (
    <p className="my-1.5 text-body leading-relaxed text-foreground/90 first:mt-0 last:mb-0">
      {children}
    </p>
  ),
  ul: ({ children }) => (
    <ul className="my-1.5 list-disc pl-5 marker:text-primary first:mt-0 last:mb-0">{children}</ul>
  ),
  ol: ({ children }) => (
    <ol className="my-1.5 list-decimal pl-5 marker:text-muted-foreground first:mt-0 last:mb-0">
      {children}
    </ol>
  ),
  li: ({ children }) => (
    <li className="my-0.5 text-body leading-relaxed text-foreground/90">{children}</li>
  ),
  a: ({ href, children }) => (
    <a
      href={href}
      target="_blank"
      rel="noopener noreferrer"
      className="text-primary underline underline-offset-2"
    >
      {children}
    </a>
  ),
  // Fenced code is a `code` inside a `pre`. The `in-[pre]` overrides turn the inline style off there.
  code: ({ className, children }) => (
    <code
      className={cn(
        "rounded bg-muted px-1 py-0.5 font-mono text-body in-[pre]:bg-transparent in-[pre]:p-0",
        className,
      )}
    >
      {children}
    </code>
  ),
  pre: ({ children }) => <CodeBlock>{children}</CodeBlock>,
  table: ({ children }) => (
    <div className="my-2 overflow-auto first:mt-0 last:mb-0">
      <table className="w-full border-collapse text-body">{children}</table>
    </div>
  ),
  th: ({ children }) => <th className="border px-2 py-1 text-left">{children}</th>,
  td: ({ children }) => <td className="border px-2 py-1 text-left">{children}</td>,
  blockquote: ({ children }) => (
    <blockquote className="my-2 border-l-2 pl-3 text-muted-foreground first:mt-0 last:mb-0">
      {children}
    </blockquote>
  ),
  hr: () => <hr className="my-3 border-border" />,
};

function CodeBlock({ children }: { children: ReactNode }) {
  const code = isValidElement<{ className?: string; children?: ReactNode }>(children)
    ? children
    : undefined;
  const language = /language-([\w-]+)/.exec(code?.props.className ?? "")?.[1] ?? "text";
  const text = reactText(code ? code.props.children : children).replace(/\n$/, "");
  return (
    <div className="my-2 min-w-0 max-w-full overflow-hidden rounded-md border bg-surface first:mt-0 last:mb-0">
      <div className="flex items-center justify-between border-b px-3 py-1 text-caption text-muted-foreground">
        <span>{language}</span>
        <CopyButton value={text} label="code" />
      </div>
      <pre className="max-w-full overflow-x-auto p-3 font-mono text-body leading-relaxed">
        {children}
      </pre>
    </div>
  );
}

/** The plain text inside React children, including the spans highlighting adds. */
function reactText(node: ReactNode): string {
  if (typeof node === "string" || typeof node === "number") {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map((child: ReactNode) => reactText(child)).join("");
  }
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return reactText(node.props.children);
  }
  return "";
}
