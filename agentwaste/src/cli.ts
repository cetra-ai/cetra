#!/usr/bin/env node
import { realpathSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { CliError, Exit, type ExitCode, type Io, realIo } from "../../node-cli/src/errors.js";
import { type SpendCommandOptions, spend } from "../../node-cli/src/spend/index.js";
import { VERSION } from "./version.js";

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export async function main(
  argv: string[],
  io: Io,
  options?: Omit<SpendCommandOptions, "cliName">,
): Promise<ExitCode> {
  if (argv.length === 1 && argv[0] === "--version") {
    io.stdout(VERSION);
    return Exit.Ok;
  }
  try {
    return await spend(argv, io, { ...options, cliName: "agentwaste" });
  } catch (error) {
    io.stderr(`agentwaste: ${message(error)}`);
    return error instanceof CliError ? error.code : Exit.Error;
  }
}

function isEntryPoint(): boolean {
  const entry = process.argv[1];
  if (entry === undefined) return false;
  try {
    return import.meta.url === pathToFileURL(realpathSync(entry)).href;
  } catch {
    return false;
  }
}

if (isEntryPoint()) {
  main(process.argv.slice(2), realIo()).then((code) => {
    process.exitCode = code;
  });
}
