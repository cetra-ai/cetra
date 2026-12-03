# Web UI

Vite + React + TypeScript. Spec: `docs/spec/11-ui.md`.

## Run

- `just web-dev` — dev server. The API is mocked from `fixtures/api`.
- `just web-dev-server` — same UI. `/api` and `/v1` are proxied to `localhost:8080`.

## Mocks

MSW reads `fixtures/api/manifest.json`. An entry's path params must match. A missing `project`, and `org` when the entry omits it, matches any value. Query matching picks the entry with the largest matching subset.

`?plan=<free|starter|pro|capped>-<50|85|100>` serves that plan at that share of its monthly units, for the usage banner, the Plan page and (on `free`) plan-limit errors on create. `capped` is Starter at its spend cap. Dev server only: the public demo build ignores `?plan=`. It is remembered for the tab's session; `?plan=none` clears it.

## API types

`just openapi` regenerates `crates/server/openapi.json` and `web/src/api/schema.gen.ts`. `pnpm --dir web run check:api` fails when the generated file is stale.

## Add a page

1. Add a route file under `web/src/routes/`. `pnpm --dir web run gen:routes` writes `routeTree.gen.ts`. Typecheck and test run it first.
2. Prefetch in the loader with `ensureQueryData` or `ensureInfiniteQueryData`.
3. Test with `renderApp` from `web/src/test/render.tsx`. Override one endpoint with `server.use`.

## Production build

`pnpm --dir web run check` lints, typechecks, tests, builds, and checks `dist/` for mock code, fixture paths and the example email outside the lazy `demo-org` chunk (D-C-35).

## Demo build

`pnpm --dir web run build:demo` builds the UI on its mocks into `dist-demo/`, with a "demo with sample data" bar and a Start free button above the top bar. `just web-demo-deploy main` deploys it to the `cetra-web-demo` Worker (`wrangler.jsonc`); CI does it on every push to `main`, and deploys a Preview for each PR that touches `web/` or `fixtures/api/`.
