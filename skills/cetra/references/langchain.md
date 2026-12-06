<!-- Generated from website/src/content/docs/docs/integrations/langchain.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# LangChain

Trace LangChain chains, agents, models and tools with cetra from Python and TypeScript, through the OpenInference LangChain instrumentation.

cetra traces LangChain chains, agents, model calls, and tool calls as a nested span tree. See also [LangGraph](https://cetra.sh/docs/integrations/langgraph/) and [Deep Agents](https://cetra.sh/docs/integrations/deepagents/).

## Install

**Python**

```bash
pip install "cetra-sdk[langchain]" langchain langchain-openai
```

**TypeScript**

```bash
npm install @cetra-ai/sdk @arizeai/openinference-instrumentation-langchain @langchain/core @langchain/openai
```

## Set up

Set `CETRA_API_KEY` (and `CETRA_BASE_URL` on cetra Cloud, e.g. `https://eu1.cetra.sh`) plus your model provider key:

**Python**

```python
import cetra
from langchain_openai import ChatOpenAI

cetra.init(instrument=["langchain"])

model = ChatOpenAI(model="gpt-4o-mini")
model.invoke("What is the weather in Paris?")

cetra.flush()
```

**TypeScript**

```ts
import { init } from "@cetra-ai/sdk";
import { langchain } from "@cetra-ai/sdk/langchain";
import * as callbacksManager from "@langchain/core/callbacks/manager";
import { ChatOpenAI } from "@langchain/openai";

init({ apiKey: process.env.CETRA_API_KEY, instrument: [langchain(callbacksManager)] });

const model = new ChatOpenAI({ model: "gpt-4o-mini" });
await model.invoke("What is the weather in Paris?");
```

## What you get

- `llm` spans for chat model calls (messages, tool definitions, tokens, USD cost), `tool` spans for tools, and `chain` spans for graph nodes.
- Run metadata such as `langgraph_node` and `langgraph_step` is kept on span metadata.

## Notes

- **LangServe:** instrument the app's LangChain code as shown above, and add an OpenTelemetry FastAPI instrumentor if you also want HTTP spans.
- **OpenLLMetry:** if you use OpenLLMetry instead of `cetra-sdk[langchain]`, graphs and nodes appear as `agent` and `chain` spans with provider `langgraph`.

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/) — explore trace trees, timelines, and transcripts.
- [Cost & tokens](https://cetra.sh/docs/tracing/cost-and-tokens/) — built-in model prices and custom overrides.
- [Online evaluation & issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/) — score production traces automatically.
