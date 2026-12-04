import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it } from "vitest";
import {
  DENSITY_STORAGE_KEY,
  PALETTE_STORAGE_KEY,
  ThemeProvider,
} from "@/components/theme-provider";
import { ThemeToggle } from "@/components/theme-toggle";
import { startAnalytics, type WireEvent } from "@/lib/analytics";

describe("ThemeToggle", () => {
  it("picking a theme is tracked", async () => {
    const sent: WireEvent[][] = [];
    const stop = startAnalytics({
      send: async (events) => {
        sent.push(events);
      },
      flushMs: 60_000,
    });
    try {
      const user = userEvent.setup();
      render(
        <ThemeProvider>
          <ThemeToggle />
        </ThemeProvider>,
      );
      await user.click(screen.getByRole("button", { name: "Theme" }));
      await user.click(screen.getByRole("menuitemradio", { name: "Dark" }));
    } finally {
      stop();
    }
    expect(sent.flat()).toEqual([{ name: "theme.changed", properties: { theme: "dark" } }]);
  });

  it("selects Dark from the menu", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    await user.click(screen.getByRole("menuitemradio", { name: "Dark" }));

    expect(document.documentElement).toHaveClass("dark");
    expect(screen.getByRole("menu")).toBeInTheDocument();
    expect(screen.getByRole("menuitemradio", { name: "Dark" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });
});

describe("ThemeToggle stays open", () => {
  it("keeps the menu open while the theme, density and palette are picked in turn", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    for (const name of ["Light", "Comfortable", "Warm Graphite", "High contrast"]) {
      await user.click(screen.getByRole("menuitemradio", { name }));
      expect(screen.getByRole("menu")).toBeInTheDocument();
      expect(screen.getByRole("menuitemradio", { name })).toHaveAttribute("aria-checked", "true");
    }
    expect(document.documentElement).not.toHaveClass("dark");
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(document.documentElement.dataset.palette).toBe("contrast");

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(document.documentElement.dataset.palette).toBe("contrast");
  });
});

describe("ThemeToggle palettes", () => {
  beforeEach(() => {
    // The shared setup clears localStorage but not the palette attribute.
    delete document.documentElement.dataset.palette;
  });

  it("lists all 6 palettes with an Accessibility group", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    expect(screen.getByText("Accessibility")).toBeInTheDocument();
    for (const label of [
      "Obsidian Teal",
      "Linear Mono",
      "Warm Graphite",
      "Deep Slate",
      "Colour-blind",
      "High contrast",
    ]) {
      expect(screen.getByRole("menuitemradio", { name: label })).toBeInTheDocument();
    }
  });

  it("picks a palette, marks it on the page, and remembers it", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    await user.click(screen.getByRole("menuitemradio", { name: "Deep Slate" }));

    expect(document.documentElement.dataset.palette).toBe("slate");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("slate");

    await user.click(screen.getByRole("menuitemradio", { name: "Obsidian Teal" }));
    expect(document.documentElement.dataset.palette).toBeUndefined();
  });

  it("previews a palette on hover and restores the saved one on Escape", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    await user.hover(screen.getByRole("menuitemradio", { name: "Warm Graphite" }));

    expect(document.documentElement.dataset.palette).toBe("warm");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBeNull();

    await user.keyboard("{Escape}");

    expect(document.documentElement.dataset.palette).toBeUndefined();
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBeNull();
  });

  it("keeps a palette picked after hovering it", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    await user.hover(screen.getByRole("menuitemradio", { name: "Linear Mono" }));
    await user.click(screen.getByRole("menuitemradio", { name: "Linear Mono" }));

    expect(document.documentElement.dataset.palette).toBe("linear");
    expect(localStorage.getItem(PALETTE_STORAGE_KEY)).toBe("linear");

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(document.documentElement.dataset.palette).toBe("linear");
  });
});

describe("ThemeToggle density", () => {
  beforeEach(() => {
    delete document.documentElement.dataset.density;
  });

  it("picks Compact, Comfortable, and Default, marks the page, and remembers it", async () => {
    const user = userEvent.setup();
    render(
      <ThemeProvider>
        <ThemeToggle />
      </ThemeProvider>,
    );

    await user.click(screen.getByRole("button", { name: "Theme" }));
    await user.click(screen.getByRole("menuitemradio", { name: "Comfortable" }));

    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("comfortable");

    expect(screen.getByRole("menuitemradio", { name: "Comfortable" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    await user.click(screen.getByRole("menuitemradio", { name: "Compact" }));
    expect(document.documentElement.dataset.density).toBe("compact");
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("compact");

    await user.click(screen.getByRole("menuitemradio", { name: "Default" }));
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(localStorage.getItem(DENSITY_STORAGE_KEY)).toBe("default");
  });
});
