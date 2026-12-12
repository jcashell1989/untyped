"""Run the gateway suite against the gateway's real dependencies.

The shared CI planner runs ``python3 -m pytest`` with the repository's test
dependencies. Provision gateway-specific versions before importing gateway
modules so a missing dependency does not stop collection:

1. Nothing to do when ``requirements.txt`` is importable at its declared
   versions (the deployed venv, any dev environment).
2. Otherwise install exactly ``requirements.txt`` into a temporary directory
   and put that directory first on ``sys.path``. This is dependency
   provisioning, not a stub: the tests then run against the versions the
   gateway ships with. ``uv pip install --target`` is used when ``uv`` is on
   PATH, ``pip install --target`` otherwise.
3. With neither, one ImportError naming the missing requirement, instead of an
   ImportError traceback from inside a gateway module.

``UNTYPED_TEST_DEPS=import`` disables step 2 for environments that
pre-provision the requirements.
"""

from __future__ import annotations

import importlib.metadata
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

GATEWAY_ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(GATEWAY_ROOT) not in sys.path:
    sys.path.insert(0, str(GATEWAY_ROOT))

REQUIREMENTS = GATEWAY_ROOT / "requirements.txt"

# `uv pip install` silently skips the installs of an activated venv when
# UV_PROJECT_ENVIRONMENT names its own packages directory. The child below
# gets an explicit --target, so the variable is dropped for it.
_ENV = {k: v for k, v in os.environ.items() if k != "UV_PROJECT_ENVIRONMENT"}


def _canonical(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name).lower()


def _requirements() -> dict[str, str]:
    """Canonical distribution name -> specifier list (``>=0.115,<1``)."""
    wanted = {}
    for line in REQUIREMENTS.read_text().splitlines():
        line = " ".join(line.split("#", 1)[0].split(";", 1)[0].split())
        if line:
            # Extras (``PyJWT[crypto]``) ship with their base package.
            name, _, specifier = line.partition(">=")
            wanted[_canonical(name.split("[")[0])] = ">=" + specifier
    return wanted


def _satisfies(version: str, specifier: str) -> bool:
    current = tuple(int(part) for part in re.findall(r"\d+", version))
    for bound in filter(None, specifier.split(",")):
        operator = next(
            (op for op in ("==", ">=", "<=", ">", "<") if bound.startswith(op)), "=="
        )
        wanted = tuple(int(p) for p in re.findall(r"\d+", bound[len(operator) :]))
        width = max(len(current), len(wanted), 1)
        left = current + (0,) * (width - len(current))
        right = wanted + (0,) * (width - len(wanted))
        comparison = {
            ">=": left >= right,
            "<=": left <= right,
            ">": left > right,
            "<": left < right,
            "==": left == right,
        }[operator]
        if not comparison:
            return False
    return True


def _unmet() -> list[str]:
    """Requirements that are not importable at their declared versions."""
    unmet = []
    for name, specifier in _requirements().items():
        try:
            version = importlib.metadata.version(name)
        except importlib.metadata.PackageNotFoundError:
            unmet.append(f"{name}: not installed")
        else:
            if not _satisfies(version, specifier):
                unmet.append(f"{name}: {version} does not satisfy {specifier}")
    return unmet


def _install_requirements() -> None:
    """Install ``requirements.txt`` into a throwaway dir; prefer that dir."""
    target = tempfile.mkdtemp(prefix="untyped-gateway-deps-")
    install = ["install", "-q", "--target", target, "-r", str(REQUIREMENTS)]
    attempts = []
    if shutil.which("uv"):
        attempts.append(["uv", "pip", *install, "--python", sys.executable])
    # Drop the version check: an old pip still installs a requirements file.
    attempts.append(
        [sys.executable, "-m", "pip", *install, "--disable-pip-version-check"]
    )
    attempts.append([sys.executable, "-m", "pip", *install])
    attempts.append([sys.executable, "-m", "uv", "pip", "--python", sys.executable])
    for command in attempts:
        try:
            subprocess.run(command, check=True, env=_ENV)
        except (OSError, subprocess.CalledProcessError):
            continue
        sys.path.insert(0, target)
        return


if _unmet():
    if os.environ.get("UNTYPED_TEST_DEPS") != "import":
        _install_requirements()
    unmet = _unmet()
    if unmet:
        raise ImportError(
            f"voice gateway requirements are not importable; install {REQUIREMENTS}: "
            + "; ".join(unmet)
        )


# The async pipeline tests carry `pytest.mark.anyio`. anyio's plugin normally
# loads through its setuptools entry point, which uv's --target install does
# not create; register the module once pytest has a plugin manager. anyio's
# own `anyio_backend` fixture defaults to asyncio and is kept as is.
try:
    from anyio import pytest_plugin as _anyio_plugin
except ImportError:
    _anyio_plugin = None


def pytest_plugin_registered(plugin: object, manager: object) -> None:
    """Register anyio's plugin when installation skipped its entry point."""
    if _anyio_plugin is None or any(
        getattr(registered, "__name__", "") == "anyio.pytest_plugin"
        for registered in manager.get_plugins()
    ):
        return
    manager.register(_anyio_plugin)
