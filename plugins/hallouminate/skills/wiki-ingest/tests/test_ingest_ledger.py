"""Black-box tests for the ingest-ledger CLI through its real entry point."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "ingest-ledger"
HELLO_ID = "64ec88ca00b268e5"


def cli(*args: str, stdin: bytes = b"") -> subprocess.CompletedProcess[bytes]:
    """Run the shipped script with no site-packages, so a third-party import fails every test."""
    return subprocess.run(
        [sys.executable, "-I", "-S", str(SCRIPT), *args],
        input=stdin,
        capture_output=True,
        check=False,
    )


def run(*args: str, stdin: bytes = b"") -> subprocess.CompletedProcess[bytes]:
    return cli("check", *args, stdin=stdin)


def source_page(title: str, canonical: str, body: str = "") -> str:
    return f"# {title}\n\nA publisher's page.\n{canonical}\n\n## Notes\n{body}\n"


class CliCase(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)
        self.sources = self.root / "sources"
        self.sources.mkdir()

    def tearDown(self) -> None:
        self.dir.cleanup()

    def page(self, name: str, text: str) -> None:
        path = self.sources / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def ok(self, *args: str, stdin: bytes = b"") -> dict[str, object]:
        result = cli(*args, stdin=stdin)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def key(self, *args: str) -> dict[str, object]:
        return self.ok("source-key", str(self.sources), *args)


class SourceKeyTest(CliCase):
    def test_url_with_no_canonical_owner_is_missing(self) -> None:
        self.page("a.md", source_page("A", "Canonical source: [A](https://a.example/doc)"))
        self.assertEqual(self.key("--url", "https://b.example/doc"), {"status": "missing", "pages": []})

    def test_canonical_line_wins_over_body_mentions(self) -> None:
        url = "https://learn.example/docs/pricing"
        self.page("codex-pricing.md", source_page("Pricing", f"Canonical source: [Pricing]({url})"))
        self.page("other.md", source_page("Other", "Canonical source: [Other](https://o.example)", f"See {url}."))
        self.page("index.md", f"# Sources\n\nCanonical source: {url}\n")
        self.assertEqual(
            self.key("--url", url),
            {
                "status": "unique",
                "pages": [{"path": "sources/codex-pricing.md", "h1": "Pricing", "canonical_url": url}],
            },
        )

    def test_two_canonical_owners_clash(self) -> None:
        url = "https://a.example/doc"
        self.page("one.md", source_page("One", f"Canonical source: [One]({url})"))
        self.page("nested/two.md", source_page("Two", f"Canonical source: <{url}>"))
        result = self.key("--url", url)
        self.assertEqual(result["status"], "clash")
        self.assertEqual([p["path"] for p in result["pages"]], ["sources/nested/two.md", "sources/one.md"])

    def test_url_normalization(self) -> None:
        self.page("a.md", source_page("A", "Canonical source: [A](HTTPS://Docs.Example.COM/Path/#intro)"))
        for same in ("https://docs.example.com/Path", "https://DOCS.example.com/Path/", "https://docs.example.com/Path#x"):
            self.assertEqual(self.key("--url", same)["status"], "unique", same)
        for different in ("http://docs.example.com/Path", "https://docs.example.com/path", "https://docs.example.com/Path//"):
            self.assertEqual(self.key("--url", different)["status"], "missing", different)

    def test_canonical_line_formats(self) -> None:
        self.page("bare.md", source_page("Bare", "Canonical source: https://bare.example/x."))
        self.page("bold.md", source_page("Bold", "- **Canonical source:** [B](https://bold.example/a_(b))"))
        self.page("local.md", source_page("Local", "Canonical source: cheese research file `research/x.md` (local)."))
        self.page(
            "fenced.md",
            "---\ntitle: x\n---\n# Fenced\n\n```markdown\nCanonical source: https://fence.example\n```\n",
        )
        pages = {p["path"]: p for p in self.key()["pages"]}
        self.assertEqual(pages["sources/bare.md"]["canonical_url"], "https://bare.example/x")
        self.assertEqual(pages["sources/bold.md"]["canonical_url"], "https://bold.example/a_(b)")
        self.assertIsNone(pages["sources/local.md"]["canonical_url"])
        self.assertIsNone(pages["sources/fenced.md"]["canonical_url"])
        self.assertEqual(pages["sources/fenced.md"]["h1"], "Fenced")

    def test_canonical_line_requires_matching_fence_close(self) -> None:
        for name, interruption in (
            ("shorter", "```"),
            ("other-character", "~~~~"),
            ("trailing-text", "```` not a close"),
        ):
            with self.subTest(name=name):
                self.page(
                    f"{name}.md",
                    "# Fenced\n\n````markdown\n"
                    f"{interruption}\nCanonical source: https://fake.example/{name}\n"
                    "````\nCanonical source: https://real.example/source\n",
                )
                self.assertEqual(self.key("--url", f"https://fake.example/{name}")["status"], "missing")
                self.assertEqual(self.key("--slug", name)["pages"][0]["canonical_url"], "https://real.example/source")

    def test_nested_parentheses_in_markdown_url_keep_canonical_identity(self) -> None:
        url = "https://example.com/a_(b_(c))"
        self.page("nested.md", source_page("Nested", f"Canonical source: [Docs]({url})"))
        self.assertEqual(
            self.key("--url", url),
            {"status": "unique", "pages": [{"path": "sources/nested.md", "h1": "Nested", "canonical_url": url}]},
        )

    def test_angle_url_keeps_terminal_exclamation_mark(self) -> None:
        url = "https://example.com/path!"
        self.page("angle.md", source_page("Angle", f"Canonical source: <{url}>"))
        self.assertEqual(
            self.key("--url", url),
            {"status": "unique", "pages": [{"path": "sources/angle.md", "h1": "Angle", "canonical_url": url}]},
        )

    def test_slug_lookup_reads_files_only(self) -> None:
        self.page("pricing.md", source_page("Pricing", "Canonical source: local notes"))
        self.assertEqual(
            self.key("--slug", "pricing"),
            {"status": "unique", "pages": [{"path": "sources/pricing.md", "h1": "Pricing", "canonical_url": None}]},
        )
        self.assertEqual(self.key("--slug", "pricing-2"), {"status": "missing", "pages": []})

    def test_listing_and_absent_directory(self) -> None:
        self.page("b.md", "no heading\n")
        self.page("a.md", source_page("A", "Canonical source: [A](https://a.example)"))
        self.assertEqual(
            self.key(),
            {
                "status": "listing",
                "pages": [
                    {"path": "sources/a.md", "h1": "A", "canonical_url": "https://a.example"},
                    {"path": "sources/b.md", "h1": None, "canonical_url": None},
                ],
            },
        )
        relative = subprocess.run(
            [sys.executable, str(SCRIPT), "source-key", ".", "--slug", "a"],
            cwd=self.sources,
            capture_output=True,
            check=False,
        )
        self.assertEqual(relative.returncode, 0, relative.stderr)
        self.assertEqual(json.loads(relative.stdout)["pages"][0]["path"], "sources/a.md")
        absent = str(self.root / "wiki" / "sources")
        self.assertEqual(self.ok("source-key", absent), {"status": "listing", "pages": []})
        self.assertEqual(self.ok("source-key", absent, "--url", "https://a.example")["status"], "missing")

    def test_bad_arguments_and_unreadable_pages(self) -> None:
        for args in (("--url", "https://a", "--slug", "a"), ("--slug", "../a"), ("--slug", "a.md"), ("--url", " ")):
            result = cli("source-key", str(self.sources), *args)
            self.assertEqual(result.returncode, 2, (args, result.stderr))
            self.assertEqual(result.stdout, b"")
        (self.sources / "bad.md").write_bytes(b"\xff\xfe")
        result = cli("source-key", str(self.sources), "--url", "https://a.example")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn(b"cannot read source page", result.stderr)
        not_dir = self.root / "file.md"
        not_dir.write_text("x", encoding="utf-8")
        self.assertEqual(cli("source-key", str(not_dir)).returncode, 3)


def ground_response(*docs: tuple[str, str | None, float]) -> bytes:
    payload = {
        "query": "q",
        "took_ms": 1,
        "stats": {"hits": len(docs)},
        "docs": {key: {"score": score, "path": path, "chunks": []} for key, path, score in docs},
        "code": {},
        "warnings": [],
    }
    return json.dumps(payload).encode()


class TitleRankTest(CliCase):
    def rank(self, response: bytes, expect: str) -> dict[str, object]:
        path = self.root / "ground.json"
        path.write_bytes(response)
        return self.ok("title-rank", str(path), "--expect", expect)

    def test_rank_orders_by_file_score(self) -> None:
        response = ground_response(
            ("/w/a.md", "a.md", 0.2),
            ("/w/sources/p.md", "sources/p.md", 0.9),
            ("/w/b.md", "b.md", 0.5),
            ("/w/c.md", "c.md", 0.1),
        )
        self.assertEqual(
            self.rank(response, "sources/p.md"),
            {"rank": 1, "top3": ["sources/p.md", "b.md", "a.md"], "status": "ok"},
        )
        self.assertEqual(self.rank(response, "a.md"), {"rank": 3, "top3": ["sources/p.md", "b.md", "a.md"], "status": "warning"})

    def test_absent_page_and_ties(self) -> None:
        response = ground_response(("/w/z.md", "z.md", 0.0), ("/w/y.md", None, 0.0))
        self.assertEqual(self.rank(response, "x.md"), {"rank": None, "top3": ["/w/y.md", "z.md"], "status": "warning"})
        self.assertEqual(self.rank(response, "z.md")["rank"], 2)
        self.assertEqual(self.rank(ground_response(), "x.md"), {"rank": None, "top3": [], "status": "warning"})

    def test_reads_stdin_path(self) -> None:
        result = cli("title-rank", "/dev/stdin", "--expect", "a.md", stdin=ground_response(("/w/a.md", "a.md", 1.0)))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["status"], "ok")

    def test_malformed_responses_are_contract_errors(self) -> None:
        bad_score = json.dumps({"docs": {"/w/a.md": {"score": "high", "path": "a.md"}}}).encode()
        for index, response in enumerate((b"", b"not json", b"[]", b'{"docs": []}', bad_score, b'{"docs": {"/a": 1}}')):
            path = self.root / f"bad{index}.json"
            path.write_bytes(response)
            result = cli("title-rank", str(path), "--expect", "a.md")
            self.assertEqual(result.returncode, 3, (response, result.stderr))
            self.assertEqual(result.stdout, b"")
        missing = cli("title-rank", str(self.root / "missing.json"), "--expect", "a.md")
        self.assertEqual(missing.returncode, 3, missing.stderr)


class SourceKeyEdgeTest(CliCase):
    def canonical(self, name: str) -> object:
        pages = {p["path"]: p for p in self.key()["pages"]}
        return pages[f"sources/{name}"]["canonical_url"]

    def test_crlf_and_bom_pages(self) -> None:
        (self.sources / "crlf.md").write_bytes(b"---\r\ntitle: x\r\n---\r\n# Crlf\r\n\r\nCanonical source: https://c.example/x\r\n")
        (self.sources / "bom.md").write_bytes(b"\xef\xbb\xbf# Bom\n\nCanonical source: https://b.example/x\n")
        pages = {p["path"]: p for p in self.key()["pages"]}
        self.assertEqual(pages["sources/crlf.md"]["h1"], "Crlf")
        self.assertEqual(pages["sources/crlf.md"]["canonical_url"], "https://c.example/x")
        self.assertEqual(pages["sources/bom.md"]["h1"], "Bom")
        self.assertEqual(pages["sources/bom.md"]["canonical_url"], "https://b.example/x")

    def test_unclosed_frontmatter_still_finds_canonical_url(self) -> None:
        self.page("open.md", "---\ntitle: x\n# Open\n\nCanonical source: https://o.example/x\n")
        self.assertEqual(self.canonical("open.md"), "https://o.example/x")

    def test_first_canonical_line_decides_even_without_url(self) -> None:
        self.page("two.md", "# T\n\nCanonical source: local notes\nCanonical source: https://later.example/x\n")
        self.assertIsNone(self.canonical("two.md"))
        self.assertEqual(self.key("--url", "https://later.example/x"), {"status": "missing", "pages": []})

    def test_link_title_and_target_edges(self) -> None:
        self.page("bracket.md", "# T\n\nCanonical source: [A [x]](https://br.example/d)\n")
        self.page("angle.md", "# T\n\nCanonical source: [A](<https://an.example/d>)\n")
        self.page("relative.md", "# T\n\nCanonical source: [doc](notes.md) see https://x.example/y\n")
        self.assertEqual(self.canonical("bracket.md"), "https://br.example/d")
        self.assertEqual(self.canonical("angle.md"), "https://an.example/d")
        self.assertIsNone(self.canonical("relative.md"))

    def test_url_normalization_edges(self) -> None:
        self.page("a.md", source_page("A", "Canonical source: https://Host.example:8443"))
        for same in ("https://host.example:8443/", "HTTPS://HOST.example:8443"):
            self.assertEqual(self.key("--url", same)["status"], "unique", same)
        for different in ("https://host.example/", "https://host.example:8444"):
            self.assertEqual(self.key("--url", different)["status"], "missing", different)

    def test_query_is_never_trimmed(self) -> None:
        self.page("q.md", source_page("Q", "Canonical source: https://q.example/x?next=/a"))
        self.assertEqual(self.key("--url", "https://q.example/x?next=/a/")["status"], "missing")
        self.assertEqual(self.key("--url", "https://q.example/x?next=/a")["status"], "unique")

    def test_userinfo_case_is_significant(self) -> None:
        self.page("u.md", source_page("U", "Canonical source: https://Bob@u.example/x"))
        self.assertEqual(self.key("--url", "https://bob@u.example/x")["status"], "missing")

    def test_ipv6_host_lowercases_and_keeps_port(self) -> None:
        self.page("v6.md", source_page("V6", "Canonical source: https://[::A]:8080/x"))
        self.assertEqual(self.key("--url", "https://[::a]:8080/x/")["status"], "unique")
        self.assertEqual(self.key("--url", "https://[::a]:8081/x")["status"], "missing")

    def test_at_in_path_or_query_is_not_userinfo(self) -> None:
        self.page("at.md", source_page("At", "Canonical source: https://At.example/Bob@Cased?e=Me@X"))
        self.assertEqual(self.key("--url", "https://at.example/Bob@Cased?e=Me@X")["status"], "unique")
        self.assertEqual(self.key("--url", "https://at.example/bob@cased?e=Me@X")["status"], "missing")
        self.assertEqual(self.key("--url", "https://at.example/Bob@Cased?e=me@x")["status"], "missing")

    def test_empty_path_with_query_matches_root_slash_with_query(self) -> None:
        self.page("rq.md", source_page("Rq", "Canonical source: https://x.example?q=1"))
        self.assertEqual(self.key("--url", "https://x.example/?q=1")["status"], "unique")
        self.assertEqual(self.key("--url", "https://x.example/?q=2")["status"], "missing")
        self.assertEqual(self.key("--url", "https://x.example")["status"], "missing")

    def test_percent_encoding_is_not_decoded_or_recased(self) -> None:
        self.page("pc.md", source_page("Pc", "Canonical source: https://pc.example/a%2Fb%2f"))
        self.assertEqual(self.key("--url", "https://pc.example/a%2Fb%2f")["status"], "unique")
        for different in ("https://pc.example/a/b/", "https://pc.example/a%2fb%2f", "https://pc.example/a%2Fb%2F"):
            self.assertEqual(self.key("--url", different)["status"], "missing", different)

    def test_lone_slash_url_is_a_clean_usage_error(self) -> None:
        self.page("ls.md", source_page("Ls", "Canonical source: https://ls.example/x"))
        result = cli("source-key", str(self.sources), "--url", "/")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(result.stdout, b"")

    def test_broken_symlink_and_directory_named_md_are_skipped(self) -> None:
        self.page("real.md", source_page("Real", "Canonical source: https://r.example"))
        (self.sources / "dir.md").mkdir()
        (self.sources / "dangling.md").symlink_to(self.root / "nowhere.md")
        self.assertEqual([p["path"] for p in self.key()["pages"]], ["sources/real.md"])

    def test_external_page_link_fails_all_lookup_modes(self) -> None:
        target = self.root / "outside.md"
        target.write_text(source_page("Out", "Canonical source: https://o.example/z"), encoding="utf-8")
        try:
            (self.sources / "link.md").symlink_to(target)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        for args in ((), ("--url", "https://o.example/z"), ("--slug", "link")):
            with self.subTest(args=args):
                result = cli("source-key", str(self.sources), *args)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertEqual(result.stdout, b"")
                self.assertIn(b"outside sources directory", result.stderr)

    def test_external_directory_link_fails_without_incomplete_match(self) -> None:
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "linked.md").write_text(source_page("Out", "Canonical source: https://o.example/z"), encoding="utf-8")
        try:
            (self.sources / "linked").symlink_to(outside, target_is_directory=True)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        for args in ((), ("--url", "https://o.example/z")):
            with self.subTest(args=args):
                result = cli("source-key", str(self.sources), *args)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertEqual(result.stdout, b"")

    def test_symlinked_sources_root_fails_all_lookup_modes(self) -> None:
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "linked.md").write_text(source_page("Out", "Canonical source: https://o.example/z"), encoding="utf-8")
        linked_root = self.root / "linked-sources"
        try:
            linked_root.symlink_to(outside, target_is_directory=True)
        except OSError as exc:
            self.skipTest(f"symlinks unavailable: {exc}")
        for args in ((), ("--url", "https://o.example/z"), ("--slug", "linked")):
            with self.subTest(args=args):
                result = cli("source-key", str(linked_root), *args)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertEqual(result.stdout, b"")


class TitleRankEdgeTest(CliCase):
    def rank_raw(self, raw: bytes, expect: str = "a.md") -> subprocess.CompletedProcess[bytes]:
        path = self.root / "g.json"
        path.write_bytes(raw)
        return cli("title-rank", str(path), "--expect", expect)

    def test_non_finite_and_odd_scores_are_contract_errors(self) -> None:
        for score in ("NaN", "Infinity", "-Infinity", "true", "null", "1" + "0" * 400):
            raw = ('{"docs": {"/w/a.md": {"score": %s, "path": "a.md"}}}' % score).encode()
            result = self.rank_raw(raw)
            self.assertEqual(result.returncode, 3, (score, result.stderr))
            self.assertEqual(result.stdout, b"")

    def test_subnormal_and_extreme_negative_scores_rank_by_value(self) -> None:
        response = ground_response(("/w/n.md", "n.md", -1e308), ("/w/s.md", "s.md", 5e-324), ("/w/z.md", "z.md", 0), ("/w/m.md", "m.md", -5e-324))
        self.assertEqual(self.ok_raw(response)["top3"], ["s.md", "z.md", "m.md"])

    def test_non_dict_top_level_is_contract_error(self) -> None:
        for raw in (b"null", b"1", b'"docs"', b'{"docs": null}', b'{}'):
            self.assertEqual(self.rank_raw(raw).returncode, 3, raw)

    def test_duplicate_paths_report_first_rank(self) -> None:
        response = ground_response(("/w/1/a.md", "a.md", 0.9), ("/w/2/a.md", "a.md", 0.5), ("/w/b.md", "b.md", 0.7))
        result = self.ok_raw(response)
        self.assertEqual(result, {"rank": 1, "top3": ["a.md", "b.md", "a.md"], "status": "ok"})

    def ok_raw(self, raw: bytes) -> dict[str, object]:
        result = self.rank_raw(raw)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_null_and_empty_path_fall_back_to_key(self) -> None:
        response = ground_response(("/w/n.md", None, 0.9), ("/w/e.md", "", 0.8))
        self.assertEqual(self.ok_raw(response)["top3"], ["/w/n.md", "/w/e.md"])

    def test_equal_scores_rank_lower_path_first_and_negative_scores_rank(self) -> None:
        response = ground_response(("/w/z.md", "z.md", -1), ("/w/y.md", "y.md", 0), ("/w/x.md", "x.md", 0))
        self.assertEqual(self.ok_raw(response)["top3"], ["x.md", "y.md", "z.md"])


class CureEdgeTest(CliCase):
    def test_malformed_url_argument_is_a_usage_error(self) -> None:
        for bad in ("https://[::1/x", "https://a.com]"):
            result = cli("source-key", str(self.sources), "--url", bad)
            self.assertEqual(result.returncode, 2, (bad, result.stderr))
            self.assertEqual(result.stdout, b"")
            self.assertIn(b"--url is not a valid URL", result.stderr)

    def test_unparseable_stored_url_reads_as_no_url(self) -> None:
        self.page("broken.md", source_page("Broken", "Canonical source: https://[draft"))
        self.page("good.md", source_page("Good", "Canonical source: [Good](https://good.example/a)"))
        self.assertEqual(
            self.key("--url", "https://good.example/a"),
            {
                "status": "unique",
                "pages": [{"path": "sources/good.md", "h1": "Good", "canonical_url": "https://good.example/a"}],
            },
        )
        pages = {p["path"]: p for p in self.key()["pages"]}
        self.assertIsNone(pages["sources/broken.md"]["canonical_url"])

    def test_index_slug_is_never_a_source_page(self) -> None:
        self.page("index.md", "# Sources\n")
        self.assertEqual(self.key("--slug", "index"), {"status": "missing", "pages": []})


class IngestLedgerTest(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)

    def tearDown(self) -> None:
        self.dir.cleanup()

    def write(self, name: str, data: bytes) -> str:
        path = self.root / name
        path.write_bytes(data)
        return str(path)

    def ok(self, *args: str, stdin: bytes = b"") -> dict[str, object]:
        result = run(*args, stdin=stdin)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_whitespace_variants_hash_identically(self) -> None:
        spaced = self.write("spaced.md", b"  Hello\n\n world\t\n")
        bom = self.write("bom.md", b"\xef\xbb\xbfHello world")
        for path in (spaced, bom):
            self.assertEqual(
                self.ok(path),
                {"source_id": HELLO_ID, "ledger": "absent", "matches": 0, "first_match": None},
            )

    def test_case_and_markdown_change_the_id(self) -> None:
        lower = self.write("lower.md", b"hello world")
        bold = self.write("bold.md", b"**Hello** world")
        for path in (lower, bold):
            self.assertNotEqual(self.ok(path)["source_id"], HELLO_ID)

    def test_missing_ledger_is_absent(self) -> None:
        source = self.write("s.md", b"Hello world")
        result = self.ok(source, "--ledger", str(self.root / "log.md"))
        self.assertEqual(result["ledger"], "absent")

    def test_ledger_miss_and_exact_field_hit(self) -> None:
        source = self.write("s.md", b"Hello world")
        empty_log = self.write("log0.md", "# Ingest Log\n\n## Log\n".encode())
        self.assertEqual(
            self.ok(source, "--ledger", empty_log),
            {"source_id": HELLO_ID, "ledger": "miss", "matches": 0, "first_match": None},
        )
        first = f"2026-10-01 · {HELLO_ID} · merged · a.md · x"
        log = "\n".join(
            [
                "# Ingest Log",
                "## Log",
                f"2026-10-01 · zz{HELLO_ID} · merged · b.md · prefix only",
                first,
                f"- 2026-10-02 · {HELLO_ID} · skipped-duplicate-hash · — · y",
                f"mentions {HELLO_ID} outside the hash field",
            ]
        )
        hit_log = self.write("log1.md", log.encode())
        self.assertEqual(
            self.ok(source, "--ledger", hit_log),
            {"source_id": HELLO_ID, "ledger": "hit", "matches": 2, "first_match": first},
        )

    def test_merged_row_alone_is_partial(self) -> None:
        source = self.write("s.md", b"Hello world")
        row = f"2026-10-01 · {HELLO_ID} · merged · a.md · x"
        log = self.write("log.md", f"# Ingest Log\n\n## Log\n{row}\n".encode())
        self.assertEqual(
            self.ok(source, "--ledger", log),
            {"source_id": HELLO_ID, "ledger": "partial", "matches": 1, "first_match": row},
        )

    def test_ingested_row_is_a_hit(self) -> None:
        source = self.write("s.md", b"Hello world")
        merged = f"2026-10-01 · {HELLO_ID} · merged · a.md · x"
        ingested = f"2026-10-01 · {HELLO_ID} · ingested · — · 1 claim"
        log = self.write("log.md", f"## Log\n{merged}\n{ingested}\n".encode())
        self.assertEqual(
            self.ok(source, "--ledger", log),
            {"source_id": HELLO_ID, "ledger": "hit", "matches": 2, "first_match": merged},
        )

    def test_repeated_runs_are_identical(self) -> None:
        source = self.write("s.md", b"Hello world")
        log = self.write("log.md", f"d · {HELLO_ID} · merged · a · b".encode())
        first = run(source, "--ledger", log)
        second = run(source, "--ledger", log)
        self.assertEqual(first.stdout, second.stdout)
        self.assertEqual(json.loads(first.stdout)["source_id"], HELLO_ID)

    def test_empty_source_is_a_usage_error(self) -> None:
        result = run(self.write("empty.md", b" \n\t"))
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, b"")

    def test_unreadable_inputs_are_contract_errors(self) -> None:
        bad = self.write("bad.md", b"\xff\xfe")
        source = self.write("s.md", b"Hello world")
        for args in ((bad,), (str(self.root / "missing.md"),), (source, "--ledger", str(self.root))):
            result = run(*args)
            self.assertEqual(result.returncode, 3, (args, result.stderr))
            self.assertEqual(result.stdout, b"")

    def test_symlink_loop_ledger_is_a_contract_error(self) -> None:
        source = self.write("s.md", b"Hello world")
        loop = self.root / "loop.md"
        loop.symlink_to(loop)
        result = run(source, "--ledger", str(loop))
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertEqual(result.stdout, b"")
        self.assertIn(b"cannot read ledger", result.stderr)


class ArgumentContractTest(CliCase):
    def test_usage_errors_are_one_json_line(self) -> None:
        commands = "Available commands: check, source-key, title-rank."
        for args, message in (
            ((), "command required"),
            (("--json",), "command required"),
            (("nope",), f'Unknown command "nope". {commands}'),
            (("source_key",), f'Unknown command "source_key". Did you mean "source-key"? {commands}'),
            (("check",), 'Command "check" parameter --source requires an argument.'),
            (("check", "s.md", "--ledger"), 'Command "check" parameter --ledger requires an argument.'),
            (("check", "s.md", "--ledger", "-"), 'Command "check" parameter --ledger requires an argument.'),
            (("check", "s.md", "--nope=1"), "Unknown option: --nope."),
            (("check", "s.md", "--led", "log.md"), "Unknown option: --led. Did you mean --ledger?"),
            (("check", "s.md", "-ledger", "log.md"), "Unknown option: -ledger. -l is not a recognized option."),
            (("check", "s.md", "log.md"), "Unused Tokens: ['log.md']."),
            (("check", "s.md", "--ledger=a", "--ledger=b"), "Parameter --ledger specified multiple times."),
            (("title-rank", "g.json"), 'Command "title-rank" parameter --expect requires an argument.'),
            (
                ("title-rank", "g.json", "--exp", "a.md"),
                'Command "title-rank" parameter --expect requires an argument. Did you mean --expect instead of --exp?',
            ),
            (("source-key", "s", "--url", "a", "--slug", "b"), "pass --url or --slug, not both"),
        ):
            with self.subTest(args=args):
                result = cli(*args)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(result.stdout, b"")
                self.assertEqual(result.stderr.decode(), json.dumps({"error": message, "exit_code": 2}) + "\n")

    def test_equivalent_argument_forms(self) -> None:
        self.page("a.md", source_page("A", "Canonical source: https://a.example/x"))
        sources = str(self.sources)
        expected = self.key("--slug", "a")
        self.assertEqual(expected["status"], "unique")
        for args in (
            ("source-key", "--slug=a", sources),
            ("source-key", "--sources-dir", sources, "--slug", "a"),
            ("source-key", f"--sources_dir={sources}", "--slug", "a"),
            ("source-key", "--slug", "a", "--", sources),
            ("--json", "source-key", sources, "--full", "--slug", "a"),
        ):
            with self.subTest(args=args):
                self.assertEqual(self.ok(*args), expected)

    def test_help_and_version(self) -> None:
        for args, usage in (
            (("--help",), "Usage: ingest-ledger COMMAND"),
            (("check", "-h"), "Usage: ingest-ledger check [OPTIONS] SOURCE"),
            (("--help", "source-key"), "Usage: ingest-ledger source-key [OPTIONS] SOURCES-DIR"),
            (("title-rank", "--help"), "Usage: ingest-ledger title-rank --expect STR GROUND-JSON"),
            (("--version",), "0.0.0"),
        ):
            with self.subTest(args=args):
                result = cli(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.decode().splitlines()[0], usage)

    def test_unexpected_exception_reports_a_traceback_file(self) -> None:
        path = self.root / "digits.json"
        path.write_text('{"docs": {"/a": {"score": %s}}}' % ("1" * 5000), encoding="utf-8")
        result = cli("title-rank", str(path), "--expect", "a")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, b"")
        error = json.loads(result.stderr)
        self.assertEqual(error["exit_code"], 1)
        self.assertTrue(error["error"].startswith("ValueError: "), error)
        saved = Path(error["traceback"])
        self.addCleanup(saved.unlink)
        self.assertIn("Traceback (most recent call last)", saved.read_text(encoding="utf-8"))

if __name__ == "__main__":
    unittest.main()
