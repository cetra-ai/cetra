"""Declarative registry of platform benchmark tools and their suite parameters."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Protocol

from target import Target

from adapters.base import ToolAdapter
from adapters.cetra import CetraAdapter, CetraDockerAdapter
from adapters.helicone import HeliconeAdapter
from adapters.laminar import LaminarAdapter
from adapters.langfuse import LangfuseAdapter
from adapters.langwatch import LangWatchAdapter
from adapters.mlflow import MlflowAdapter
from adapters.opik import OpikAdapter
from adapters.phoenix import PhoenixAdapter


class AdapterFactory(Protocol):
    def __call__(
        self,
        target: Target,
        repo_root: Path,
        profile: str = "default",
        *,
        cpus: float | None = None,
        memory: str | None = None,
    ) -> ToolAdapter: ...


@dataclass(frozen=True)
class ToolSpec:
    name: str
    factory: AdapterFactory
    in_default_suite: bool
    truemax_candidate_rates: tuple[int, ...]
    default_preload_rate: float
    default_mixed_rates: tuple[float, ...]
    wow_search_iters: int = 10
    extended_search_timeout_secs: float = 45.0
    extended_search_warm_iters: int = 5
    extended_search_budget_secs: float = 25.0
    default_top_model_override: str | None = None


def _make_cetra(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return CetraAdapter(target, repo_root, profile)


def _make_cetra_docker(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    return CetraDockerAdapter(target, repo_root, profile, cpus=cpus, memory=memory)


def _make_phoenix(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    return PhoenixAdapter(target, repo_root, profile, cpus=cpus, memory=memory)


def _make_langfuse(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return LangfuseAdapter(target, repo_root, profile)


def _make_laminar(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return LaminarAdapter(target, repo_root, profile)


def _make_opik(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return OpikAdapter(target, repo_root, profile)


def _make_mlflow(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    return MlflowAdapter(target, repo_root, profile, cpus=cpus, memory=memory)


def _make_langwatch(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return LangWatchAdapter(target, repo_root, profile)


def _make_helicone(
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    del cpus, memory
    return HeliconeAdapter(target, repo_root, profile)


TOOL_REGISTRY: dict[str, ToolSpec] = {
    "cetra": ToolSpec(
        name="cetra",
        factory=_make_cetra,
        in_default_suite=True,
        truemax_candidate_rates=(43000, 42000, 40000, 38000, 36000, 32000),
        default_preload_rate=10000.0,
        default_mixed_rates=(1000.0, 4000.0),
    ),
    "langfuse": ToolSpec(
        name="langfuse",
        factory=_make_langfuse,
        in_default_suite=True,
        truemax_candidate_rates=(1500, 1250, 1000, 750),
        default_preload_rate=1500.0,
        default_mixed_rates=(1000.0,),
    ),
    "laminar": ToolSpec(
        name="laminar",
        factory=_make_laminar,
        in_default_suite=True,
        truemax_candidate_rates=(850, 750, 500, 250),
        default_preload_rate=1000.0,
        default_mixed_rates=(1000.0,),
    ),
    "phoenix": ToolSpec(
        name="phoenix",
        factory=_make_phoenix,
        in_default_suite=True,
        truemax_candidate_rates=(200, 150, 100, 50),
        default_preload_rate=80.0,
        default_mixed_rates=(50.0,),
        wow_search_iters=3,
        extended_search_timeout_secs=120.0,
        extended_search_warm_iters=2,
        extended_search_budget_secs=130.0,
        default_top_model_override="claude-sonnet-4",
    ),
    "opik": ToolSpec(
        name="opik",
        factory=_make_opik,
        in_default_suite=True,
        truemax_candidate_rates=(2000, 1500, 1000, 750, 500, 250),
        default_preload_rate=1000.0,
        default_mixed_rates=(1000.0,),
        wow_search_iters=10,
        extended_search_timeout_secs=45.0,
        extended_search_warm_iters=5,
        extended_search_budget_secs=25.0,
        default_top_model_override=None,
    ),
    "mlflow": ToolSpec(
        name="mlflow",
        factory=_make_mlflow,
        in_default_suite=True,
        truemax_candidate_rates=(500, 250, 150, 100, 50),
        default_preload_rate=100.0,
        default_mixed_rates=(50.0,),
        wow_search_iters=3,
        extended_search_timeout_secs=120.0,
        extended_search_warm_iters=2,
        extended_search_budget_secs=130.0,
        default_top_model_override=None,
    ),
    "langwatch": ToolSpec(
        name="langwatch",
        factory=_make_langwatch,
        in_default_suite=True,
        truemax_candidate_rates=(2000, 1500, 1000, 750, 500, 250),
        default_preload_rate=500.0,
        default_mixed_rates=(500.0,),
        wow_search_iters=10,
        extended_search_timeout_secs=45.0,
        extended_search_warm_iters=5,
        extended_search_budget_secs=25.0,
        default_top_model_override=None,
    ),
    "helicone": ToolSpec(
        name="helicone",
        factory=_make_helicone,
        in_default_suite=True,
        truemax_candidate_rates=(500, 250, 150, 100, 50),
        default_preload_rate=100.0,
        default_mixed_rates=(50.0,),
        wow_search_iters=10,
        extended_search_timeout_secs=45.0,
        extended_search_warm_iters=5,
        extended_search_budget_secs=25.0,
        default_top_model_override=None,
    ),
    "cetra-docker": ToolSpec(
        name="cetra-docker",
        factory=_make_cetra_docker,
        in_default_suite=False,
        truemax_candidate_rates=(43000, 42000, 40000, 38000, 36000, 32000),
        default_preload_rate=10000.0,
        default_mixed_rates=(1000.0, 4000.0),
    ),
}

ALL_TOOLS: tuple[str, ...] = tuple(TOOL_REGISTRY.keys())
BENCHMARK_TOOLS: tuple[str, ...] = tuple(
    name for name, spec in TOOL_REGISTRY.items() if spec.in_default_suite
)


def get_tool_spec(name: str) -> ToolSpec:
    spec = TOOL_REGISTRY.get(name)
    if spec is None:
        raise ValueError(f"unknown tool: {name}")
    return spec


def make_adapter(
    name: str,
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    return get_tool_spec(name).factory(target, repo_root, profile, cpus=cpus, memory=memory)
