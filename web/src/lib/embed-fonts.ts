/**
 * When embedded on the same origin (cetra.sh/demo/), copies the parent document's `@font-face`
 * rules for Inter Variable and JetBrains Mono Variable if `copy-demo.mjs` has not already injected
 * `#cetra-inherited-fonts` at build time (e.g. during local dev).
 */
export function inheritParentFonts(): void {
  if (document.getElementById("cetra-inherited-fonts")) {
    return;
  }
  try {
    if (window.parent === window || window.parent.location.origin !== window.location.origin) {
      return;
    }
    const rules: string[] = [];
    for (const sheet of Array.from(window.parent.document.styleSheets)) {
      let cssRules: CSSRuleList;
      try {
        cssRules = sheet.cssRules;
      } catch {
        continue;
      }
      for (const rule of Array.from(cssRules)) {
        if (
          rule instanceof CSSFontFaceRule &&
          (rule.cssText.includes("Inter Variable") ||
            rule.cssText.includes("JetBrains Mono Variable"))
        ) {
          rules.push(rule.cssText);
        }
      }
    }
    if (rules.length > 0) {
      const style = document.createElement("style");
      style.id = "cetra-inherited-fonts";
      style.textContent = rules.join("\n");
      document.head.appendChild(style);
    }
  } catch {
    // Cross-origin parent or blocked stylesheet access: fall back to system sans/mono.
  }
}
