import { expect, it } from "vitest";
import { groupHeading, pluralGroupLabel } from "@/components/dashboard/widget-table";

it("names the group column after the breakdown field, a map field by its key", () => {
  expect(groupHeading("release")).toBe("release");
  expect(groupHeading("metadata['repository']")).toBe("repository");
  expect(groupHeading("attributes['gen_ai.system']")).toBe("gen_ai.system");
  expect(groupHeading("resource_attributes['service.version']")).toBe("service.version");
  expect(groupHeading(undefined)).toBe("Group");
});

it("pluralizes group labels cleanly, including consonant+y nouns like repository", () => {
  expect(pluralGroupLabel("model", 1)).toBe("1 model");
  expect(pluralGroupLabel("model", 6)).toBe("6 models");
  expect(pluralGroupLabel("metadata['repository']", 1)).toBe("1 repository");
  expect(pluralGroupLabel("metadata['repository']", 5)).toBe("5 repositories");
  expect(pluralGroupLabel("models", 4)).toBe("4 models");
});
