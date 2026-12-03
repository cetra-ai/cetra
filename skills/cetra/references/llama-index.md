<!-- Generated from website/src/content/docs/docs/integrations/llama-index.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# LlamaIndex

Trace LlamaIndex with cetra from Python, with the OpenInference LlamaIndex instrumentation.

cetra can trace LlamaIndex queries, retrievals and model calls from Python through the OpenInference LlamaIndex instrumentation.

## Install

```bash
pip install "cetra-sdk[llama-index]" llama-index
```

## Set up

```python
import cetra
from llama_index.core import Document, VectorStoreIndex

cetra.init(instrument=["llama-index"])

index = VectorStoreIndex.from_documents(
    [Document(text="cetra runs as a single binary with embedded storage.")]
)
response = index.as_query_engine().query("How does cetra deploy?")
print(response)

cetra.flush()
```

## What you get

cetra reads the spans of the OpenInference LlamaIndex instrumentation with the OpenInference convention. cetra supports the OpenInference `retriever`, `reranker` and `embedding` span kinds. See [Semantic conventions](https://cetra.sh/docs/concepts/conventions/).

## Limits

- No captured spans of this instrumentation are in the repository. The only check is an SDK test that imports the instrumentor when the extra is installed. This page does not say which LlamaIndex operations are traced.
- If a field is missing, look at the span's **Attributes** tab and compare it with [Span attributes](https://cetra.sh/docs/reference/attributes/).

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/): read the trace as a tree and a timeline.
- [Cost and tokens](https://cetra.sh/docs/tracing/cost-and-tokens/): how cost is computed from the token counts.
- [Online evaluation and issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/): score these traces automatically.
