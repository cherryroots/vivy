#!/opt/venv/bin/python3
"""CLI shim for `typst` backed by the Python `typst` package."""

from __future__ import annotations

import argparse
import pathlib
import sys
from typing import Any

import typst


def main() -> None:
    args = sys.argv[1:]
    if args and args[0] == "compile":
        args = args[1:]
    parser = argparse.ArgumentParser(prog="typst")
    parser.add_argument("input")
    parser.add_argument("output", nargs="?")
    parser.add_argument("-f", "--format", dest="fmt", default=None)
    parser.add_argument("--root", default=None)
    ns = parser.parse_args(args)
    out = ns.output or str(pathlib.Path(ns.input).with_suffix("." + (ns.fmt or "pdf")))
    kwargs: dict[str, Any] = {"output": out}
    if ns.fmt:
        kwargs["format"] = ns.fmt
    if ns.root:
        kwargs["root"] = ns.root
    typst.compile(ns.input, **kwargs)


if __name__ == "__main__":
    main()
