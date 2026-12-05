<!-- Generated from website/src/content/docs/docs/integrations/crewai.mdx by website/scripts/skill-references.mjs. Do not edit: run `just docs-gen`. -->

# CrewAI

Trace CrewAI with cetra from Python, with the OpenInference CrewAI instrumentation.

cetra can trace CrewAI crews, agents, tasks and tool uses from Python through the OpenInference CrewAI instrumentation.

## Install

```bash
pip install "cetra-sdk[crewai]" crewai
```

## Set up

```python
import cetra
from crewai import Agent, Crew, Task

cetra.init(instrument=["crewai"])

researcher = Agent(
    role="Researcher",
    goal="Answer the question concisely.",
    backstory="Helpful research assistant.",
)
task = Task(
    description="Summarize why OpenTelemetry helps debug AI agents.",
    expected_output="Two sentences.",
    agent=researcher,
)
crew = Crew(agents=[researcher], tasks=[task])
crew.kickoff()

cetra.flush()
```

## What you get

cetra reads the spans of the OpenInference CrewAI instrumentation with the OpenInference convention. See [Semantic conventions](https://cetra.sh/docs/concepts/conventions/).

## Next

- [Inspecting traces](https://cetra.sh/docs/tracing/inspecting-traces/): read the trace as a tree and a timeline.
- [Cost and tokens](https://cetra.sh/docs/tracing/cost-and-tokens/): how cost is computed from the token counts.
- [Online evaluation and issues](https://cetra.sh/docs/evaluation/online-evaluation-and-issues/): score these traces automatically.
