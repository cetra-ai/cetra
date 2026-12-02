"""Execution target abstraction (local now; remote SSH can plug in without changing adapters)."""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol


@dataclass(frozen=True)
class CmdResult:
    returncode: int
    stdout: str
    stderr: str


class Target(Protocol):
    """Host where the system under test (SUT) runs."""

    @property
    def host(self) -> str: ...

    def run(
        self,
        cmd: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        check: bool = True,
        timeout: float | None = None,
    ) -> CmdResult: ...

    def popen(
        self,
        cmd: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        stdout_path: Path | None = None,
    ) -> subprocess.Popen[bytes]: ...

    def docker_prefix(self) -> list[str]: ...

    def read_proc_rss_bytes(self, pid: int) -> int: ...

    def dir_size_bytes(self, path: Path) -> int: ...

    def machine_info(self) -> dict[str, object]: ...


class LocalTarget:
    """Runs commands and measures resources on the local machine."""

    def __init__(self, host: str = "127.0.0.1") -> None:
        self._host = host
        self._use_sudo_docker = self._detect_sudo_docker()

    @property
    def host(self) -> str:
        return self._host

    @staticmethod
    def _detect_sudo_docker() -> bool:
        try:
            res = subprocess.run(
                ["docker", "info"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
                timeout=5,
            )
            return res.returncode != 0
        except OSError:
            return True

    def docker_prefix(self) -> list[str]:
        return ["sudo", "docker"] if self._use_sudo_docker else ["docker"]

    def run(
        self,
        cmd: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        check: bool = True,
        timeout: float | None = None,
    ) -> CmdResult:
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)
        proc = subprocess.run(
            cmd,
            env=merged_env,
            cwd=str(cwd) if cwd else None,
            capture_output=True,
            text=True,
            check=False,
            timeout=timeout,
        )
        if check and proc.returncode != 0:
            raise RuntimeError(
                f"command failed ({proc.returncode}): {' '.join(cmd)}\n"
                f"stdout: {proc.stdout[-1000:]}\nstderr: {proc.stderr[-1000:]}"
            )
        return CmdResult(proc.returncode, proc.stdout, proc.stderr)

    def popen(
        self,
        cmd: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        stdout_path: Path | None = None,
    ) -> subprocess.Popen[bytes]:
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)
        if stdout_path is not None:
            stdout_path.parent.mkdir(parents=True, exist_ok=True)
            log_file = stdout_path.open("wb")
            return subprocess.Popen(
                cmd,
                env=merged_env,
                cwd=str(cwd) if cwd else None,
                stdout=log_file,
                stderr=subprocess.STDOUT,
            )
        return subprocess.Popen(
            cmd,
            env=merged_env,
            cwd=str(cwd) if cwd else None,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def read_proc_rss_bytes(self, pid: int) -> int:
        status_path = Path(f"/proc/{pid}/status")
        if not status_path.exists():
            return 0
        for line in status_path.read_text().splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2:
                    return int(parts[1]) * 1024
        return 0

    def dir_size_bytes(self, path: Path) -> int:
        if not path.exists():
            return 0
        res = self.run(["du", "-sb", str(path)], check=False)
        if res.returncode == 0 and res.stdout.strip():
            return int(res.stdout.strip().split()[0])
        return 0

    def machine_info(self) -> dict[str, object]:
        cpu_model = "unknown"
        cpu_count = os.cpu_count() or 0
        cpuinfo = Path("/proc/cpuinfo")
        if cpuinfo.exists():
            for line in cpuinfo.read_text().splitlines():
                if line.startswith("model name"):
                    cpu_model = line.split(":", 1)[1].strip()
                    break
        ram_bytes = 0
        meminfo = Path("/proc/meminfo")
        if meminfo.exists():
            for line in meminfo.read_text().splitlines():
                if line.startswith("MemTotal:"):
                    ram_bytes = int(line.split()[1]) * 1024
                    break
        docker_ver = ""
        res = self.run([*self.docker_prefix(), "--version"], check=False)
        if res.returncode == 0:
            docker_ver = res.stdout.strip()
        disk_total = shutil.disk_usage("/").total
        return {
            "host": self._host,
            "cpu_model": cpu_model,
            "vcpus": cpu_count,
            "ram_bytes": ram_bytes,
            "ram_gib": round(ram_bytes / (1024**3), 2),
            "disk_total_gib": round(disk_total / (1024**3), 1),
            "kernel": platform.release(),
            "arch": platform.machine(),
            "docker_version": docker_ver,
        }
