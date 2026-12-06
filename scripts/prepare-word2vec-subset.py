#!/usr/bin/env python3
"""Trim a word2vec text file to the loader's 64 MiB model budget.

The local message index accepts a UTF-8 ``vocabulary_size dimensions`` header
followed by one token and its float weights per line. Large pretrained files
can be cut down to the most frequent prefix while keeping the model valid.
"""

import argparse
import math
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--max-bytes", type=int, default=64 * 1024 * 1024 - 64)
    args = parser.parse_args()

    with args.source.open("rb") as source:
        header = source.readline().split()
        if len(header) != 2:
            raise SystemExit("source is not a word2vec text file")
        declared_terms, dimensions = (int(value) for value in header)
        lines = []
        total = 0
        for line in source:
            if not line.strip():
                continue
            try:
                fields = line.decode("utf-8").split()
            except UnicodeDecodeError:
                continue
            if len(fields) != dimensions + 1:
                # A whitespace-only or multi-word token cannot be addressed by
                # the loader's whitespace split, so leave it out.
                continue
            try:
                weights = (float(value) for value in fields[1:])
                if not all(math.isfinite(value) for value in weights):
                    continue
            except ValueError:
                continue
            if total + len(line) > args.max_bytes:
                break
            lines.append(line)
            total += len(line)

    if not lines:
        raise SystemExit("no terms fit the requested size")
    if len(lines) > declared_terms:
        raise SystemExit("source has fewer terms than its header declares")
    with args.output.open("wb") as output:
        output.write(f"{len(lines)} {dimensions}\n".encode("ascii"))
        output.writelines(lines)

    size = args.output.stat().st_size
    if size > args.max_bytes:
        raise SystemExit("output exceeds the requested size")
    print(f"{len(lines)} terms, {dimensions} dimensions, {size} bytes")


if __name__ == "__main__":
    main()
