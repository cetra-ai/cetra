const SLUG_SHAPE = /^[a-z0-9]+(-[a-z0-9]+)*$/;

/** Project slugs the UI routes reserve (the server's `PROJECT_RESERVED`). */
const RESERVED = new Set(["settings"]);

/**
 * Why `slug` cannot be a project slug, or undefined when it can: 2 to 48 characters of
 * `[a-z0-9-]`, no dash at either end or doubled, never `settings` (spec 09). The server checks
 * the same rules; this gives the message before the request.
 */
export function projectSlugError(slug: string): string | undefined {
  if (slug.length === 0) {
    return "Enter a slug.";
  }
  if (slug.length < 2 || slug.length > 48 || !SLUG_SHAPE.test(slug)) {
    return "Use 2 to 48 lowercase letters, digits and single dashes, starting and ending with a letter or digit.";
  }
  if (RESERVED.has(slug)) {
    return `"${slug}" is reserved. Choose another slug.`;
  }
  return undefined;
}
