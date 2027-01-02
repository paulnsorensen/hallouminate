"""Opt-in FreshStack file retrieval. IDs are offsets in sorted document order."""

import argparse
import json
import math
import re
import sqlite3
import sys
from collections.abc import Iterable
from contextlib import closing
from fractions import Fraction
from pathlib import Path
from typing import cast

STOP = {
    "a",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "but",
    "by",
    "can",
    "do",
    "does",
    "for",
    "from",
    "has",
    "have",
    "he",
    "here",
    "how",
    "i",
    "if",
    "in",
    "is",
    "it",
    "its",
    "just",
    "like",
    "me",
    "my",
    "not",
    "of",
    "on",
    "or",
    "she",
    "should",
    "so",
    "than",
    "that",
    "the",
    "them",
    "then",
    "there",
    "they",
    "this",
    "to",
    "want",
    "was",
    "were",
    "what",
    "when",
    "where",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
}


def file_index(bodies: Iterable[str]) -> sqlite3.Connection:
    db = sqlite3.connect(":memory:")
    try:
        _ = db.execute("CREATE VIRTUAL TABLE files USING fts5(body)")
        _ = db.executemany(
            "INSERT INTO files(rowid, body) VALUES (?, ?)", enumerate(bodies)
        )
        db.commit()
        return db
    except Exception:
        db.close()
        raise


def combine(ground: list[int], whole: list[int]) -> list[int]:
    """Lock the first five ground files. Score duplicates across arms, not within one."""
    scores: dict[int, Fraction] = {}
    for arm in (ground, whole):
        if len(arm) > 50 or len(arm) != len(set(arm)):
            raise ValueError("Expected up to 50 distinct files per retrieval arm")
        for rank, doc in enumerate(arm):
            scores[doc] = scores.get(doc, Fraction()) + Fraction(1, 60 + rank)
    first = ground[:5]
    rest = sorted(scores.keys() - set(first), key=lambda doc: (-scores[doc], doc))
    return (first + rest)[:50]


def retrieve(
    db: sqlite3.Connection, query: str, ground: list[int]
) -> tuple[dict[int, str], list[int]]:
    """Retrieve from all files, not just ground hits. Include evidence for new files."""
    words: list[str] = re.findall("[a-z0-9]+", query.lower())
    terms = dict.fromkeys(word for word in words if len(word) >= 2 and word not in STOP)
    hits: dict[int, str] = {}
    if terms:
        expression = " OR ".join(f'"{term}"' for term in terms)
        rows = db.execute(
            """SELECT rowid, snippet(files, 0, '', '', '…', 20)
               FROM files WHERE files MATCH ? ORDER BY rank, rowid LIMIT 50""",
            (expression,),
        )
        hits = dict(cast(Iterable[tuple[int, str]], rows))
    return hits, combine(ground, list(hits))


def json_object(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise TypeError("Expected a JSON object")
    return cast(dict[str, object], value)


def evaluate(
    response: object, corpus: str, ids: dict[str, int], db: sqlite3.Connection
) -> dict[str, object]:
    """Keep the original chunk evidence for every hit shared by the two arms."""
    response = json_object(response)
    query = response.get("query")
    docs = json_object(response.get("docs"))
    if not isinstance(query, str) or not query.strip():
        raise ValueError("Expected a nonempty query")
    if response.get("warnings") != []:
        raise ValueError("Expected a warning-free ground response")

    original: dict[int, dict[str, object]] = {}
    scores: dict[int, float] = {}
    for value in docs.values():
        doc = json_object(value)
        if doc.get("corpus") != corpus or doc.get("stale") is not False:
            raise ValueError("Expected fresh results from one corpus")
        path, score = doc.get("path"), doc.get("score")
        if not isinstance(path, str) or path not in ids or ids[path] in original:
            raise ValueError("Expected distinct paths from the snapshot")
        if (
            not isinstance(score, (int, float))
            or isinstance(score, bool)
            or not math.isfinite(score)
        ):
            raise ValueError("Expected a finite ground score")
        if not isinstance(doc.get("chunks"), list) or not doc["chunks"]:
            raise ValueError("Expected ground chunk evidence")
        original[ids[path]] = doc
        scores[ids[path]] = score

    ground = sorted(scores, key=lambda i: (-scores[i], i))
    whole, mixed = retrieve(db, query, ground)
    names = list(ids)
    return {
        "query": query,
        "ground": [names[i] for i in ground],
        "whole": [names[i] for i in whole],
        "mixed": [names[i] for i in mixed],
        "evidence": [
            original[i]
            if i in original
            else {"path": names[i], "source": "fts5", "snippet": whole[i]}
            for i in mixed
        ],
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    _ = parser.add_argument(
        "snapshot", type=Path, help="Flat directory of UTF-8 .txt files"
    )
    _ = parser.add_argument(
        "corpus", help="Name of the ground corpus for that snapshot"
    )
    _ = parser.add_argument(
        "--jsonl", action="store_true", help="Read and emit one JSON object per line"
    )
    args = parser.parse_args()
    snapshot = cast(Path, args.snapshot)
    corpus = cast(str, args.corpus)
    try:
        files = sorted(snapshot.glob("*.txt"))
        if not files or any(p.is_symlink() or not p.is_file() for p in files):
            raise ValueError("Expected a nonempty snapshot of regular .txt files")
        ids = {p.name: i for i, p in enumerate(files)}
        with closing(file_index(p.read_text(encoding="utf-8") for p in files)) as db:
            lines = sys.stdin if cast(bool, args.jsonl) else [sys.stdin.read()]
            for line in lines:
                response = cast(object, json.loads(line))
                print(json.dumps(evaluate(response, corpus, ids, db)))
    except (OSError, TypeError, ValueError, sqlite3.Error, OverflowError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
