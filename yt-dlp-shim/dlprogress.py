"""yt-dlp's download progress as the shim reads it: the arguments that make yt-dlp print one
parseable line per update, and the parser of that line. The shim hands what it parses to
GET /download/progress while a /download runs."""
import math
from typing import Optional

PREFIX = "octo-progress"

# One line per update: the prefix, bytes downloaded, exact total, estimated total. A field yt-dlp
# does not have prints as NA. --newline puts each update on its own line, which a pipe reads.
TEMPLATE = (
    f"download:{PREFIX} %(progress.downloaded_bytes)s "
    "%(progress.total_bytes)s %(progress.total_bytes_estimate)s"
)
ARGS = ["--newline", "--progress-template", TEMPLATE]


def _number(token: str) -> Optional[float]:
    try:
        value = float(token)
    except ValueError:
        return None
    return value if math.isfinite(value) and value >= 0 else None


def parse_progress_line(line: str) -> Optional[float]:
    """The fraction (0 to 1) a progress line says, or None for any other line or a line that
    cannot say (no total yet). The exact total wins over the estimate."""
    parts = line.split()
    if len(parts) != 4 or parts[0] != PREFIX:
        return None
    done = _number(parts[1])
    if done is None:
        return None
    total = _number(parts[2]) or _number(parts[3])
    if not total:
        return None
    return round(min(1.0, done / total), 4)
