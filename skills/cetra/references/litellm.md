<!-- Generated from website/src/content/docs/docs/integrations/litellm.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# LiteLLM

Trace LiteLLM calls with cetra from Python, with the OpenInference LiteLLM instrumentation.

cetra can trace LiteLLM calls from Python through the OpenInference LiteLLM instrumentation.

Running the LiteLLM Proxy instead? See [LiteLLM Proxy](https://cetra.sh/docs/integrations/litellm-proxy/).

## Install

```bash
pip install "cetra-sdk[litellm]" litellm
```

## Set up

```python
import litellm

import cetra

cetra.init(instrument=["litellm"])

litellm.completion(
    model="gpt-4o-mini",
    messages=[{"role": "user", "content": "What is the weather in Paris?"}],
)

cetra.flush()
```

## What you get

cetra reads the spans of the OpenInference LiteLLM instrumentation with the OpenInference convention. See [Semantic conventions](https://cetra.sh/docs/concepts/conventions/).

## Next

- [Traces](https://cetra.sh/docs/tracing/inspecting-traces/): read the trace as a tree and a timeline.
- [Cost and tokens](https://cetra.sh/docs/tracing/cost-and-tokens/): how cost is computed from the token counts.
- [Online rules](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/): score these traces automatically.
