// Expressive Code config loaded automatically by astro-expressive-code for Markdown and <Code>.
export default {
  plugins: [
    {
      name: "copy-button-aria-label",
      hooks: {
        postprocessRenderedBlock({ renderData }) {
          const walk = (node) => {
            if (!node || typeof node !== "object") return;
            if (
              node.tagName === "button" &&
              node.properties?.title &&
              !node.properties["aria-label"]
            ) {
              node.properties["aria-label"] = String(node.properties.title);
            }
            if (Array.isArray(node.children)) {
              for (const child of node.children) walk(child);
            }
          };
          walk(renderData.blockAst);
        },
      },
    },
  ],
};
