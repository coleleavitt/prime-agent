"""The stand-in a snapshot restore puts where a pickled file handle was.

A restore never reopens a saved file: reopening a path saved with a `"w"` mode
truncates it (#3082), and a saved descriptor number now belongs to something
else. The handle comes back as a `ClosedFile` that keeps `name` and `mode` and
fails every I/O call like any closed file, so a container holding a handle
still revives. It lives outside `rlm.repl` because the kernel runs that module
as `__main__`, where a pickled class reference would resolve against the
user's namespace instead.
"""

from __future__ import annotations

import io
from typing import Any


def _closed(*_args: Any, **_kwargs: Any) -> Any:
    raise ValueError("I/O operation on closed file.")


class ClosedFile(io.IOBase):
    """A closed file restored from a snapshot; reopen `name` with `open()` to use it again."""

    def __init__(self, name: Any, mode: Any) -> None:
        super().__init__()
        self.name = name
        self.mode = mode
        self.close()

    read = read1 = readinto = readline = readlines = _closed
    write = writelines = seek = tell = truncate = fileno = _closed

    def __reduce__(self) -> tuple[Any, ...]:
        return (ClosedFile, (self.name, self.mode))

    def __repr__(self) -> str:
        return f"<closed file {self.name!r} mode {self.mode!r} (restored from a snapshot; reopen it)>"
