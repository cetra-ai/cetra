<!-- Generated from website/src/content/docs/docs/integrations/dspy.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# DSPy

Trace DSPy with cetra from Python, with the OpenInference DSPy instrumentation.

cetra can trace DSPy modules and model calls from Python through the OpenInference DSPy instrumentation.

## Install

```bash
pip install "cetra-sdk[dspy]" dspy
```

## Set up

```python
import cetra
import dspy

cetra.init(instrument=["dspy"])

dspy.configure(lm=dspy.LM("openai/gpt-4o-mini"))
predict = dspy.Predict("question -> answer")
result = predict(question="What is the capital of France?")
print(result.answer)

cetra.flush()
```

## What you get

cetra reads the spans of the OpenInference DSPy instrumentation with the OpenInference convention. See [Semantic conventions](https://cetra.sh/docs/concepts/conventions/).

## Limits

- No captured spans of this instrumentation are in the repository. The only check is an SDK test that imports the instrumentor when the extra is installed. This page does not say which DSPy operations are traced.
- If a field is missing, look at the span's **Attributes** tab and compare it with [Span attributes](https://cetra.sh/docs/reference/attributes/).

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/): read the trace as a tree and a timeline.
- [Cost and tokens](https://cetra.sh/docs/tracing/cost-and-tokens/): how cost is computed from the token counts.
- [Online evaluation and issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/): score these traces automatically.
