"""Make the gateway importable however pytest is invoked.

The suite runs both from this directory and from the repository root
(``pytest server/tests``); adding the package's parent directory keeps
``import untyped_gateway`` working in both cases.
"""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
