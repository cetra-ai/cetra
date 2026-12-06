"""Per-tool benchmark adapters."""

from __future__ import annotations

from pathlib import Path

from target import Target

from adapters.base import (
    ApiResult,
    DockerComposeAdapter,
    EndpointRunners,
    IngestConfig,
    ToolAdapter,
    http_json,
    parse_docker_mem_bytes,
    utc_window_24h,
)
from adapters.cetra import CetraAdapter, CetraDockerAdapter
from adapters.laminar import LaminarAdapter
from adapters.langfuse import LangfuseAdapter
from adapters.phoenix import PhoenixAdapter


def make_adapter(
    name: str,
    target: Target,
    repo_root: Path,
    profile: str = "default",
    *,
    cpus: float | None = None,
    memory: str | None = None,
) -> ToolAdapter:
    if name == "cetra":
        return CetraAdapter(target, repo_root, profile)
    if name == "cetra-docker":
        return CetraDockerAdapter(target, repo_root, profile, cpus=cpus, memory=memory)
    if name == "phoenix":
        return PhoenixAdapter(target, repo_root, profile, cpus=cpus, memory=memory)
    if name == "langfuse":
        return LangfuseAdapter(target, repo_root, profile)
    if name == "laminar":
        return LaminarAdapter(target, repo_root, profile)
    raise ValueError(f"unknown tool: {name}")


__all__ = [
    "ApiResult",
    "CetraAdapter",
    "CetraDockerAdapter",
    "DockerComposeAdapter",
    "EndpointRunners",
    "IngestConfig",
    "LaminarAdapter",
    "LangfuseAdapter",
    "PhoenixAdapter",
    "ToolAdapter",
    "http_json",
    "make_adapter",
    "parse_docker_mem_bytes",
    "utc_window_24h",
]
