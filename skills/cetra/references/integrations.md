<!-- Generated from website/src/content/docs/docs/integrations/index.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# Integrations

The frameworks, providers and instrumentation libraries cetra works with and how each is connected.

Use this page to find how to connect your framework, provider or instrumentation library to cetra.

## Providers

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [Amazon Bedrock](https://cetra.sh/docs/integrations/bedrock/) | ✓ | — | `instrument=["bedrock"]` |
| [Anthropic](https://cetra.sh/docs/integrations/anthropic/) | ✓ | ✓ | `instrument=["anthropic"]` or `anthropic(Anthropic)` |
| [Azure OpenAI](https://cetra.sh/docs/integrations/azure-openai/) | ✓ | ✓ | `instrument=["openai"]` |
| [Baidu Qianfan](https://cetra.sh/docs/integrations/qianfan/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Baseten](https://cetra.sh/docs/integrations/baseten/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [BytePlus ModelArk](https://cetra.sh/docs/integrations/byteplus/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Cerebras](https://cetra.sh/docs/integrations/cerebras/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Cloudflare Workers AI](https://cetra.sh/docs/integrations/cloudflare-workers-ai/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Cohere](https://cetra.sh/docs/integrations/cohere/) | ✓ | — | `instrument=["cohere"]` |
| [CometAPI](https://cetra.sh/docs/integrations/cometapi/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Databricks](https://cetra.sh/docs/integrations/databricks/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [DeepInfra](https://cetra.sh/docs/integrations/deepinfra/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [DeepSeek](https://cetra.sh/docs/integrations/deepseek/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Doubleword](https://cetra.sh/docs/integrations/doubleword/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Fireworks AI](https://cetra.sh/docs/integrations/fireworks/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Google Gen AI](https://cetra.sh/docs/integrations/google-genai/) | ✓ | — | `instrument=["google-genai"]` |
| [Groq](https://cetra.sh/docs/integrations/groq/) | ✓ | — | `instrument=["groq"]` |
| [Hugging Face Inference Providers](https://cetra.sh/docs/integrations/hugging-face/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Hyperbolic](https://cetra.sh/docs/integrations/hyperbolic/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [IBM watsonx.ai](https://cetra.sh/docs/integrations/watsonx/) | ✓ | — | OpenLLMetry watsonx instrumentation |
| [LiteLLM](https://cetra.sh/docs/integrations/litellm/) | ✓ | — | `instrument=["litellm"]` |
| [MiniMax](https://cetra.sh/docs/integrations/minimax/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Mistral AI](https://cetra.sh/docs/integrations/mistral/) | ✓ | — | `instrument=["mistralai"]` |
| [Moonshot AI (Kimi)](https://cetra.sh/docs/integrations/moonshot/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Nebius AI Studio](https://cetra.sh/docs/integrations/nebius/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Novita AI](https://cetra.sh/docs/integrations/novita/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [NVIDIA NIM](https://cetra.sh/docs/integrations/nvidia-nim/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Ollama](https://cetra.sh/docs/integrations/ollama/) | ✓ | — | `instrument=["ollama"]` |
| [OpenAI](https://cetra.sh/docs/integrations/openai/) | ✓ | ✓ | `instrument=["openai"]` or `openai(OpenAI)` |
| [OpenRouter](https://cetra.sh/docs/integrations/openrouter/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Perplexity](https://cetra.sh/docs/integrations/perplexity/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Qwen (Alibaba Cloud Model Studio)](https://cetra.sh/docs/integrations/qwen/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [SambaNova](https://cetra.sh/docs/integrations/sambanova/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Sarvam AI](https://cetra.sh/docs/integrations/sarvam/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Together AI](https://cetra.sh/docs/integrations/together/) | ✓ | — | `instrument=["together"]` |
| [Vertex AI](https://cetra.sh/docs/integrations/vertex-ai/) | ✓ | — | `instrument=["google-genai"]` |
| [vLLM](https://cetra.sh/docs/integrations/vllm/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Volcengine Ark](https://cetra.sh/docs/integrations/volcengine/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [xAI](https://cetra.sh/docs/integrations/xai/) | ✓ | ✓ | OpenAI client with the provider's base URL |
| [Z.ai (GLM)](https://cetra.sh/docs/integrations/z-ai/) | ✓ | ✓ | OpenAI client with the provider's base URL |

- [Amazon Bedrock](https://cetra.sh/docs/integrations/bedrock/): Bedrock calls from Python.
- [Anthropic](https://cetra.sh/docs/integrations/anthropic/): Messages, streaming, thinking and cache tokens.
- [Azure OpenAI](https://cetra.sh/docs/integrations/azure-openai/): Azure OpenAI through the OpenAI SDK.
- [Cohere](https://cetra.sh/docs/integrations/cohere/): Cohere v2 chat from Python.
- [Google Gen AI](https://cetra.sh/docs/integrations/google-genai/): Gemini through the Google Gen AI SDK.
- [Groq](https://cetra.sh/docs/integrations/groq/): Groq SDK and the OpenAI client.
- [LiteLLM](https://cetra.sh/docs/integrations/litellm/): LiteLLM calls from Python.
- [Mistral AI](https://cetra.sh/docs/integrations/mistral/): Mistral AI from Python.
- [Novita AI](https://cetra.sh/docs/integrations/novita/): Novita through the OpenAI client.
- [Ollama](https://cetra.sh/docs/integrations/ollama/): Local models through the Ollama SDK.
- [OpenAI](https://cetra.sh/docs/integrations/openai/): Chat, Responses API and embeddings.
- [OpenRouter](https://cetra.sh/docs/integrations/openrouter/): Any model through OpenRouter, priced by its publisher.
- [Together AI](https://cetra.sh/docs/integrations/together/): Together SDK and the OpenAI client.
- [Vertex AI](https://cetra.sh/docs/integrations/vertex-ai/): Gemini on Vertex AI.

## Gateways

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [Bifrost](https://cetra.sh/docs/integrations/bifrost/) | — | — | the gateway's `otel` plugin |
| [Cloudflare AI Gateway](https://cetra.sh/docs/integrations/cloudflare-ai-gateway/) | ✓ | ✓ | OpenAI client with the gateway's base URL |
| [Envoy AI Gateway](https://cetra.sh/docs/integrations/envoy-ai-gateway/) | — | — | the gateway's OpenTelemetry environment |
| [Helicone](https://cetra.sh/docs/integrations/helicone/) | ✓ | ✓ | OpenAI client with the gateway's base URL |
| [Kong AI Gateway](https://cetra.sh/docs/integrations/kong/) | — | — | the `opentelemetry` plugin |
| [LiteLLM Proxy](https://cetra.sh/docs/integrations/litellm-proxy/) | ✓ | — | the proxy's `otel` callback |
| [Portkey](https://cetra.sh/docs/integrations/portkey/) | ✓ | ✓ | OpenAI client with the gateway's base URL |
| [TrueFoundry](https://cetra.sh/docs/integrations/truefoundry/) | ✓ | ✓ | OpenAI client with the gateway's base URL |
| [Vercel AI Gateway](https://cetra.sh/docs/integrations/vercel-ai-gateway/) | ✓ | ✓ | OpenAI client with the gateway's base URL |

- [Bifrost](https://cetra.sh/docs/integrations/bifrost/): Chain and LLM spans per call, with the reported cost.
- [Envoy AI Gateway](https://cetra.sh/docs/integrations/envoy-ai-gateway/): One LLM span per call, priced from the table.
- [LiteLLM Proxy](https://cetra.sh/docs/integrations/litellm-proxy/): Routed calls with the cost the proxy computes.

## Frameworks

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [AG2](https://cetra.sh/docs/integrations/ag2/) | ✓ | — | AG2's own telemetry middleware |
| [Agent Spec](https://cetra.sh/docs/integrations/agent-spec/) | ✓ | — | OpenInference's Agent Spec instrumentor |
| [Agno](https://cetra.sh/docs/integrations/agno/) | ✓ | — | `instrument=["agno"]` |
| [aisuite](https://cetra.sh/docs/integrations/aisuite/) | ✓ | — | the instrumentation of each provider SDK |
| [Atomic Agents](https://cetra.sh/docs/integrations/atomic-agents/) | ✓ | — | its `AtomicAgentsInstrumentor` |
| [AutoGen](https://cetra.sh/docs/integrations/autogen/) | ✓ | — | `instrument=["autogen-agentchat"]` |
| [Bedrock AgentCore](https://cetra.sh/docs/integrations/bedrock-agentcore/) | ✓ | — | Strands' own OpenTelemetry spans |
| [BeeAI Framework](https://cetra.sh/docs/integrations/beeai/) | ✓ | — | `instrument=["beeai"]` |
| [Claude Agent SDK](https://cetra.sh/docs/integrations/claude-agent-sdk/) | ✓ | ✓ | Claude Code's OpenTelemetry spans |
| [Cloudflare Agents](https://cetra.sh/docs/integrations/cloudflare-agents/) | — | ✓ | Cloudflare's OTLP destination |
| [CrewAI](https://cetra.sh/docs/integrations/crewai/) | ✓ | — | `instrument=["crewai"]` |
| [Deep Agents](https://cetra.sh/docs/integrations/deepagents/) | ✓ | — | `instrument=["langchain"]` |
| [DSPy](https://cetra.sh/docs/integrations/dspy/) | ✓ | — | `instrument=["dspy"]` |
| [eve](https://cetra.sh/docs/integrations/eve/) | — | ✓ | its `otelIntegration` |
| [Flue](https://cetra.sh/docs/integrations/flue/) | — | ✓ | `@flue/opentelemetry` |
| [Google ADK](https://cetra.sh/docs/integrations/google-adk/) | ✓ | — | ADK's own OpenTelemetry spans |
| [Graphite](https://cetra.sh/docs/integrations/graphite/) | ✓ | — | grafi's OTLP/gRPC export |
| [Guardrails AI](https://cetra.sh/docs/integrations/guardrails/) | ✓ | — | `instrument=["openai"]` plus Guardrails' own spans |
| [Haystack](https://cetra.sh/docs/integrations/haystack/) | ✓ | — | `instrument=["haystack"]` |
| [Instructor](https://cetra.sh/docs/integrations/instructor/) | ✓ | — | `instrument=["instructor", "openai"]` |
| [LangChain](https://cetra.sh/docs/integrations/langchain/) | ✓ | ✓ | `instrument=["langchain"]` or `langchain(…)` |
| [LangGraph](https://cetra.sh/docs/integrations/langgraph/) | ✓ | ✓ | `instrument=["langchain"]` |
| [LlamaIndex](https://cetra.sh/docs/integrations/llama-index/) | ✓ | — | `instrument=["llama-index"]` |
| [Mastra](https://cetra.sh/docs/integrations/mastra/) | — | ✓ | Mastra's OpenTelemetry exporter |
| [Microsoft Agent Framework](https://cetra.sh/docs/integrations/agent-framework/) | ✓ | — | Agent Framework's own OpenTelemetry spans |
| [Mirascope](https://cetra.sh/docs/integrations/mirascope/) | ✓ | — | Mirascope's `ops` traces |
| [NVIDIA NeMo Agent Toolkit](https://cetra.sh/docs/integrations/nemo-agent-toolkit/) | ✓ | — | its OTLP exporter |
| [OpenAI Agents SDK](https://cetra.sh/docs/integrations/openai-agents/) | ✓ | — | `instrument=["openai-agents"]` |
| [OpenHands](https://cetra.sh/docs/integrations/openhands/) | ✓ | — | Laminar SDK's OTLP export |
| [Pydantic AI](https://cetra.sh/docs/integrations/pydantic-ai/) | ✓ | — | Pydantic AI's own OpenTelemetry spans |
| [Semantic Kernel](https://cetra.sh/docs/integrations/semantic-kernel/) | ✓ | — | Semantic Kernel's own OpenTelemetry spans |
| [smolagents](https://cetra.sh/docs/integrations/smolagents/) | ✓ | — | `instrument=["smolagents"]` |
| [Strands Agents](https://cetra.sh/docs/integrations/strands/) | ✓ | — | Strands' own OpenTelemetry spans |
| [TanStack AI](https://cetra.sh/docs/integrations/tanstack-ai/) | — | ✓ | OpenInference's TanStack AI middleware |
| [Temporal](https://cetra.sh/docs/integrations/temporal/) | ✓ | — | Temporal's OpenAI Agents plugin |
| [Vercel AI SDK](https://cetra.sh/docs/integrations/vercel-ai-sdk/) | — | ✓ | `aiTelemetry()` |
| [VoltAgent](https://cetra.sh/docs/integrations/voltagent/) | — | ✓ | VoltAgent's own OpenTelemetry spans |
| [Spring AI](https://cetra.sh/docs/integrations/spring-ai/) | — | — | Java, Spring Boot with Micrometer or OpenInference |
| [LangChain4j](https://cetra.sh/docs/integrations/langchain4j/) | — | — | Java, OpenInference's model listener |
| [Quarkus LangChain4j](https://cetra.sh/docs/integrations/quarkus-langchain4j/) | — | — | Java, the `quarkus-opentelemetry` extension |
| [Koog](https://cetra.sh/docs/integrations/koog/) | — | — | Kotlin, its OpenTelemetry feature |
| [Microsoft.Extensions.AI](https://cetra.sh/docs/integrations/extensions-ai/) | — | — | .NET, `UseOpenTelemetry()` on the client |
| [Genkit Go](https://cetra.sh/docs/integrations/genkit-go/) | — | — | Go, its `otelgenai` plugin |
| [openai-go](https://cetra.sh/docs/integrations/openai-go/) | — | — | Go, OpenInference Go's middleware |
| [ruby_llm](https://cetra.sh/docs/integrations/ruby-llm/) | — | — | Ruby, its built-in `RubyLLM::OpenTelemetry` |
| [rig](https://cetra.sh/docs/integrations/rig/) | — | — | Rust, `tracing` spans exported by `tracing-opentelemetry` |
| [Arconia](https://cetra.sh/docs/integrations/arconia/) | — | — | Java, its OpenInference starter for Spring AI |

- [AG2](https://cetra.sh/docs/integrations/ag2/): Agent runs and tool calls.
- [Agent Spec](https://cetra.sh/docs/integrations/agent-spec/): Agent runs, model calls and tool calls, without token counts.
- [Agno](https://cetra.sh/docs/integrations/agno/): Agent runs, model calls and tools.
- [Atomic Agents](https://cetra.sh/docs/integrations/atomic-agents/): Agent runs, model calls and the tools you call yourself.
- [AutoGen](https://cetra.sh/docs/integrations/autogen/): AgentChat agents, model calls and tools.
- [Bedrock AgentCore](https://cetra.sh/docs/integrations/bedrock-agentcore/): AgentCore agents, through their Strands spans.
- [BeeAI Framework](https://cetra.sh/docs/integrations/beeai/): Agents in Python.
- [Claude Agent SDK](https://cetra.sh/docs/integrations/claude-agent-sdk/): Claude Code turns inside your app.
- [CrewAI](https://cetra.sh/docs/integrations/crewai/): CrewAI from Python.
- [Deep Agents](https://cetra.sh/docs/integrations/deepagents/): LangChain Deep Agents.
- [DSPy](https://cetra.sh/docs/integrations/dspy/): DSPy from Python.
- [eve](https://cetra.sh/docs/integrations/eve/): Agent turns, steps, model calls and tools.
- [Flue](https://cetra.sh/docs/integrations/flue/): Agent runs, model calls and tools, with content on by default.
- [Google ADK](https://cetra.sh/docs/integrations/google-adk/): Agent Development Kit runs.
- [Guardrails AI](https://cetra.sh/docs/integrations/guardrails/): Guards, validators and the checked call.
- [Haystack](https://cetra.sh/docs/integrations/haystack/): Pipelines and model calls.
- [Instructor](https://cetra.sh/docs/integrations/instructor/): Structured outputs and their model calls.
- [LangChain](https://cetra.sh/docs/integrations/langchain/): Chains, agents, models and tools.
- [LangGraph](https://cetra.sh/docs/integrations/langgraph/): Graphs, nodes and tools.
- [LlamaIndex](https://cetra.sh/docs/integrations/llama-index/): LlamaIndex from Python.
- [Mastra](https://cetra.sh/docs/integrations/mastra/): Agent runs, steps and tool calls.
- [Microsoft Agent Framework](https://cetra.sh/docs/integrations/agent-framework/): Agents and workflow steps.
- [Mirascope](https://cetra.sh/docs/integrations/mirascope/): Ops traces, model calls and tool loops.
- [OpenAI Agents SDK](https://cetra.sh/docs/integrations/openai-agents/): Agent runs and function tools.
- [OpenHands](https://cetra.sh/docs/integrations/openhands/): SDK conversations, steps and tools.
- [Pydantic AI](https://cetra.sh/docs/integrations/pydantic-ai/): Agent runs, model calls and tool calls.
- [Semantic Kernel](https://cetra.sh/docs/integrations/semantic-kernel/): Agents, plugin functions and model calls.
- [smolagents](https://cetra.sh/docs/integrations/smolagents/): Agent steps, model calls and tools.
- [Strands Agents](https://cetra.sh/docs/integrations/strands/): Event loop cycles, model calls and tools.
- [TanStack AI](https://cetra.sh/docs/integrations/tanstack-ai/): Chat runs, model calls and tool calls.
- [Temporal](https://cetra.sh/docs/integrations/temporal/): Agent workflows on Temporal, with their model calls.
- [Vercel AI SDK](https://cetra.sh/docs/integrations/vercel-ai-sdk/): Versions 4 to 7.
- [VoltAgent](https://cetra.sh/docs/integrations/voltagent/): Agent runs, model calls and tools, with the session.
- [Spring AI](https://cetra.sh/docs/integrations/spring-ai/): Model calls and tools from Spring Boot, on one of two routes.
- [LangChain4j](https://cetra.sh/docs/integrations/langchain4j/): Model calls with messages, tokens and cost.
- [Quarkus LangChain4j](https://cetra.sh/docs/integrations/quarkus-langchain4j/): AI services, model calls and tools in one trace.
- [Koog](https://cetra.sh/docs/integrations/koog/): Agent runs, graph nodes, model calls and tools.
- [Microsoft.Extensions.AI](https://cetra.sh/docs/integrations/extensions-ai/): Chat calls with messages and tokens, and tool calls.

## Apps and tools

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [Azure AI Evaluation](https://cetra.sh/docs/integrations/azure-ai-evaluation/) | ✓ | — | `cetra.score` with the evaluators' results |
| [Browser Use](https://cetra.sh/docs/integrations/browser-use/) | ✓ | — | Pydantic AI's own OpenTelemetry spans |
| [Cleanlab](https://cetra.sh/docs/integrations/cleanlab/) | ✓ | — | `cetra.score` with Cleanlab's trustworthiness score |
| [Cognee](https://cetra.sh/docs/integrations/cognee/) | ✓ | — | its built-in OTLP export |
| [EverOS](https://cetra.sh/docs/integrations/everos/) | ✓ | — | its built-in OTLP export |
| [Gradio](https://cetra.sh/docs/integrations/gradio/) | ✓ | — | the instrumentation of the client library |
| [Harbor and Terminal-Bench](https://cetra.sh/docs/integrations/harbor/) | ✓ | — | Harbor's OTLP protobuf export, sent as files |
| [Langflow](https://cetra.sh/docs/integrations/langflow/) | ✓ | — | the Traceloop export that Langflow includes |
| [LiveKit Agents](https://cetra.sh/docs/integrations/livekit-agents/) | ✓ | — | LiveKit's own OpenTelemetry spans |
| [LobeChat](https://cetra.sh/docs/integrations/lobechat/) | — | — | LobeChat's telemetry variables |
| [MCP](https://cetra.sh/docs/integrations/mcp/) | ✓ | — | the MCP SDK's own OpenTelemetry spans |
| [n8n](https://cetra.sh/docs/integrations/n8n/) | — | — | n8n's OpenTelemetry export |
| [OpenLIT](https://cetra.sh/docs/integrations/openlit/) | ✓ | — | OpenLIT's own OpenTelemetry instrumentation |
| [Pipecat](https://cetra.sh/docs/integrations/pipecat/) | ✓ | — | Pipecat's built-in tracing |
| [Pixeltable](https://cetra.sh/docs/integrations/pixeltable/) | ✓ | — | `opentelemetry-instrumentation-pixeltable` |
| [Prompt Flow](https://cetra.sh/docs/integrations/prompt-flow/) | ✓ | — | Prompt Flow's own OpenTelemetry setup |
| [Promptfoo](https://cetra.sh/docs/integrations/promptfoo/) | — | — | Promptfoo's own OpenTelemetry export |
| [Ragas](https://cetra.sh/docs/integrations/ragas/) | ✓ | — | `cetra.score` with Ragas metric results |
| [Stagehand](https://cetra.sh/docs/integrations/stagehand/) | — | ✓ | the `telemetry` option of the Stagehand SDK |
| [UQLM](https://cetra.sh/docs/integrations/uqlm/) | ✓ | — | `cetra.score` with UQLM's scorer results |
| [Vector databases](https://cetra.sh/docs/integrations/vector-databases/) | ✓ | — | OpenLIT's or OpenLLMetry's vector instrumentors |

- [Browser Use](https://cetra.sh/docs/integrations/browser-use/): Browser agent runs, model calls and tools.
- [EverOS](https://cetra.sh/docs/integrations/everos/): Memory add, flush and search calls, with their model and embedding calls.
- [Langflow](https://cetra.sh/docs/integrations/langflow/): Flow runs, components and model calls.
- [LiveKit Agents](https://cetra.sh/docs/integrations/livekit-agents/): Agent sessions, turns, model calls and tools.
- [MCP](https://cetra.sh/docs/integrations/mcp/): Tool calls across MCP clients and servers.
- [n8n](https://cetra.sh/docs/integrations/n8n/): Workflow runs, nodes and the tokens of AI nodes.
- [OpenLIT](https://cetra.sh/docs/integrations/openlit/): Model, embedding and vector database spans.
- [Pipecat](https://cetra.sh/docs/integrations/pipecat/): Conversations, turns and each model call.
- [Prompt Flow](https://cetra.sh/docs/integrations/prompt-flow/): Traced functions and their OpenAI calls.
- [Promptfoo](https://cetra.sh/docs/integrations/promptfoo/): Eval cases, provider calls and graders.
- [Vector databases](https://cetra.sh/docs/integrations/vector-databases/): Chroma, Qdrant, Milvus, Pinecone and Weaviate calls.

## Coding agents

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [Claude Code](https://cetra.sh/docs/integrations/claude-code/) | — | — | `cetra agents setup claude-code` |
| [Codex CLI](https://cetra.sh/docs/integrations/codex/) | — | — | `cetra agents setup codex` |
| [Gemini CLI](https://cetra.sh/docs/integrations/gemini-cli/) | — | — | `cetra agents setup gemini-cli` |
| [Qwen Code](https://cetra.sh/docs/integrations/qwen-code/) | — | — | `cetra agents setup qwen-code` |
| [Pi](https://cetra.sh/docs/integrations/pi/) | — | — | `cetra agents setup pi` |
| [OpenClaw](https://cetra.sh/docs/integrations/openclaw/) | — | — | `cetra agents setup openclaw` |
| [OpenCode](https://cetra.sh/docs/integrations/opencode/) | — | — | `cetra agents setup opencode` |
| [Goose](https://cetra.sh/docs/integrations/goose/) | — | — | `cetra agents setup goose` |
| [Oh My Pi](https://cetra.sh/docs/integrations/oh-my-pi/) | — | — | `cetra agents setup oh-my-pi` |
| [GitHub Copilot](https://cetra.sh/docs/integrations/copilot/) | — | — | `cetra agents setup copilot` |
| [Hermes Agent](https://cetra.sh/docs/integrations/hermes-agent/) | — | — | the `hermes-otel` community plugin |
| [Augment Code](https://cetra.sh/docs/integrations/augment-code/) | — | — | its `otel` extension's environment variables |
| [Devin SDK](https://cetra.sh/docs/integrations/devin-sdk/) | — | — | the SDK's session tracing |
| [Omnigent](https://cetra.sh/docs/integrations/omnigent/) | — | — | Omnigent's telemetry environment variables |

- [Claude Code](https://cetra.sh/docs/integrations/claude-code/): Prompts, model calls and tools, with the Claude Agent SDK.
- [Codex CLI](https://cetra.sh/docs/integrations/codex/): Turns and tool calls from codex exec.
- [Gemini CLI](https://cetra.sh/docs/integrations/gemini-cli/): Model calls and tool batches.
- [Qwen Code](https://cetra.sh/docs/integrations/qwen-code/): Model calls and tool calls, with the session.
- [Pi](https://cetra.sh/docs/integrations/pi/): Prompts, model calls and tools through cetra's pi extension.
- [OpenClaw](https://cetra.sh/docs/integrations/openclaw/): Agent runs, model calls and tools through its diagnostics plugin.
- [OpenCode](https://cetra.sh/docs/integrations/opencode/): Prompts, model calls and tools through cetra's OpenCode plugin.
- [Goose](https://cetra.sh/docs/integrations/goose/): Replies, model calls and tools through its OpenTelemetry environment.
- [Oh My Pi](https://cetra.sh/docs/integrations/oh-my-pi/): Runs, model calls and tools through its .env file.
- [GitHub Copilot](https://cetra.sh/docs/integrations/copilot/): Copilot CLI and VS Code Copilot Chat.
- [Hermes Agent](https://cetra.sh/docs/integrations/hermes-agent/): Turns, model calls and tools through its telemetry plugin.

## Instrumentation libraries

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [OpenInference](https://cetra.sh/docs/integrations/openinference/) | ✓ | ✓ | point its exporter at cetra |
| [OpenLLMetry (Traceloop)](https://cetra.sh/docs/integrations/openllmetry/) | ✓ | ✓ | point its exporter at cetra |
| [OpenTelemetry GenAI](https://cetra.sh/docs/integrations/opentelemetry-genai/) | ✓ | ✓ | the official `opentelemetry-instrumentation-*` packages |

- [OpenInference](https://cetra.sh/docs/integrations/openinference/): Arize's instrumentation, with any exporter.
- [OpenLLMetry](https://cetra.sh/docs/integrations/openllmetry/): Traceloop's instrumentation and SDK.
- [OpenTelemetry GenAI](https://cetra.sh/docs/integrations/opentelemetry-genai/): The official GenAI instrumentation packages.

## Migrating

| Integration | Python | TypeScript | How |
|---|---|---|---|
| [From Arize Phoenix](https://cetra.sh/docs/integrations/from-phoenix/) | ✓ | ✓ | point OpenInference's OTLP exporter at cetra |
| [From Braintrust](https://cetra.sh/docs/integrations/from-braintrust/) | ✓ | ✓ | redirect OTLP export or swap in the cetra SDK |
| [From Helicone](https://cetra.sh/docs/integrations/from-helicone/) | ✓ | ✓ | drop the proxy for the cetra SDK or redirect OpenLLMetry |
| [From Laminar](https://cetra.sh/docs/integrations/from-laminar/) | ✓ | — | keep the Laminar SDK, export its spans to cetra |
| [From Langfuse](https://cetra.sh/docs/integrations/from-langfuse/) | ✓ | — | keep the Langfuse SDK, export its spans to cetra |
| [From LangSmith](https://cetra.sh/docs/integrations/from-langsmith/) | ✓ | ✓ | swap in the cetra SDK or redirect OpenTelemetry export |
| [From Opik](https://cetra.sh/docs/integrations/from-opik/) | ✓ | ✓ | redirect OTLP export or swap in the cetra SDK |

- [From Arize Phoenix](https://cetra.sh/docs/integrations/from-phoenix/): Keep OpenInference and point its OTLP exporter at cetra.
- [From Braintrust](https://cetra.sh/docs/integrations/from-braintrust/): Redirect OTLP export or replace wrap_openai with the cetra SDK.
- [From Helicone](https://cetra.sh/docs/integrations/from-helicone/): Drop the inline proxy for the cetra SDK or redirect OpenLLMetry.
- [From Laminar](https://cetra.sh/docs/integrations/from-laminar/): Keep the Laminar SDK and send its spans to cetra.
- [From Langfuse](https://cetra.sh/docs/integrations/from-langfuse/): Keep the Langfuse SDK and send its spans to cetra.
- [From LangSmith](https://cetra.sh/docs/integrations/from-langsmith/): Move LangChain and LangGraph traces via the cetra SDK or OTLP.
- [From Opik](https://cetra.sh/docs/integrations/from-opik/): Redirect OTLP export or replace track_openai with the cetra SDK.

A ✓ for TypeScript means a helper in `@cetra-ai/sdk` or native OpenTelemetry support. A dash means no SDK helper exists for that language: you can still use the library's own OpenTelemetry instrumentation with [Instrument your app](https://cetra.sh/docs/get-started/instrument/#sending-plain-opentelemetry). A dash in both language columns means the page is for another language, named in the How column (Java, Kotlin, .NET, Go, Ruby, Rust).

Anything else that speaks OpenTelemetry works through [Instrument your app](https://cetra.sh/docs/get-started/instrument/#sending-plain-opentelemetry).
