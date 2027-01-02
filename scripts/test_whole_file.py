"""Focused tests for the blind, single-corpus whole-file prototype."""

import json
import subprocess
import sys
import unittest
from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory

from scripts.whole_file import combine, file_index, retrieve


class WholeFiles(unittest.TestCase):
    def test_independent_evidence_survives_the_cut(self) -> None:
        docs = ["rouge"] * 7 + ["quartzsignal " + ("rouge " * 900) + "bluestone"]
        with closing(file_index(iter(docs))) as db:
            bm, mixed = retrieve(db, "quartzsignal bluestone", [4, 2, 1, 5, 6, 0])
        self.assertEqual(list(bm), [7])
        self.assertIn("quartzsignal", bm[7])
        self.assertEqual(mixed, [4, 2, 1, 5, 6, 7, 0])

    def test_fts_terms_ties_and_empty_results(self) -> None:
        with closing(file_index(iter(["rare", "rare", "nothing"]))) as db:
            bm, mixed = retrieve(db, 'rare "RARE" + OR ()', [])
            self.assertEqual(list(bm), [0, 1])
            self.assertEqual(mixed, [0, 1])
            self.assertEqual(retrieve(db, "how can I?", [1]), ({}, [1]))
            self.assertEqual(retrieve(db, "missing", []), ({}, []))

    def test_rank_sum_keeps_original_positions_and_no_duplicates(self) -> None:
        lists = combine([9, 8, 7, 6, 5, 4, 3], [0, 3, 4, 9])
        self.assertEqual(lists, [9, 8, 7, 6, 5, 3, 4, 0])
        combined = combine(list(range(50)), list(range(50, 100)))
        self.assertEqual(combined[:6], [0, 1, 2, 3, 4, 50])
        self.assertEqual(len(set(combined)), 50)
        self.assertEqual(len(combined), 50)

    def test_duplicate_rejected(self) -> None:
        with self.assertRaises(ValueError):
            _ = combine([1, 1], [2])

    def test_pipe_ground_json(self) -> None:
        with TemporaryDirectory() as tmp:
            snapshot = Path(tmp)
            for n in range(7):
                body = "quartzsignal" if n == 6 else "rouge"
                _ = (snapshot / f"{n}.txt").write_text(body, encoding="utf-8")
            docs = {
                str(i): {
                    "path": f"{i}.txt",
                    "corpus": "fresh",
                    "stale": False,
                    "score": i,
                    "chunks": [{"snippet": "rouge"}],
                }
                for i in range(6)
            }
            response: dict[str, object] = {
                "query": "quartzsignal",
                "docs": docs,
                "warnings": [],
            }
            command = [
                sys.executable,
                str(Path(__file__).with_name("whole_file.py")),
                tmp,
                "fresh",
            ]
            run = subprocess.run(
                command,
                input=json.dumps(response),
                capture_output=True,
                text=True,
                check=True,
            )
            expected = [f"{i}.txt" for i in reversed(range(6))]
            evidence = [docs[str(i)] for i in range(5, 0, -1)]
            added = {"path": "6.txt", "source": "fts5", "snippet": "quartzsignal"}
            self.assertEqual(
                json.loads(run.stdout),
                {
                    "query": "quartzsignal",
                    "ground": expected,
                    "whole": ["6.txt"],
                    "mixed": expected[:5] + ["6.txt", "0.txt"],
                    "evidence": [*evidence, added, docs["0"]],
                },
            )

            for change in (
                {"stale": True},
                {"corpus": "other"},
                {"path": "absent.txt"},
            ):
                with self.subTest(change=change):
                    invalid = {**response, "docs": {"0": {**docs["0"], **change}}}
                    run = subprocess.run(
                        command,
                        input=json.dumps(invalid),
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertNotEqual(run.returncode, 0)
                    self.assertEqual(run.stdout, "")
