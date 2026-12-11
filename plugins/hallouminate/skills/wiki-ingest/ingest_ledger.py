"""Deterministic wiki-ingest helpers: the log.md ledger, source-page identity, and title rank."""

from __future__ import annotations

import hashlib
import json
import math
import os
import re
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

import fromargs

app = fromargs.App(
    "ingest-ledger",
    help="Check the wiki-ingest log.md ledger, source-page identity, and source-title rank.",
)

SOURCE_ID_LENGTH = 16
FIELD_SEPARATOR = "·"
ENCODING = "utf-8-sig"
COMPLETION_ACTIONS = frozenset({"ingested", "skipped-duplicate-hash"})
CANONICAL_PREFIX = "canonical source:"
LINE_DECORATION = " \t>-*_"
FENCE = re.compile(r"^[ \t]*(`{3,}|~{3,})")
MARKDOWN_LINK_TARGET = re.compile(r"\]\(\s*")
BARE_URL = re.compile(r"<?([A-Za-z][A-Za-z0-9+.-]*://[^\s<>]+)")
URL_TRAILING_PUNCTUATION = ".,;:!?"
TOP_RANKED = 3


def unreadable(exc: Exception, path: Path, role: str) -> fromargs.CliError:
    return fromargs.contract_error(exc, context=f"cannot read {role} {path}")


def read_text(path: Path, role: str) -> str:
    try:
        return path.read_text(encoding=ENCODING)
    except (OSError, UnicodeError) as exc:
        raise unreadable(exc, path, role) from exc


def read_ledger(path: Path | None) -> str | None:
    """Return the ledger text, or None when there is no ledger file."""
    if path is None:
        return None
    try:
        return path.read_text(encoding=ENCODING)
    except FileNotFoundError:
        return None
    except (OSError, UnicodeError) as exc:
        raise unreadable(exc, path, "ledger") from exc


def normalize(text: str) -> str:
    return " ".join(text.split())


def row_fields(row: str) -> tuple[str, str] | None:
    """Return the source id and action of a log row, or None for a non-row line."""
    fields = row.split(FIELD_SEPARATOR)
    if len(fields) < 3:
        return None
    return fields[1].strip(), fields[2].strip()


@app.command
def check(source: Path, *, ledger: Path | None = None) -> dict[str, str | int | None]:
    """Hash the SOURCE file and report how the LEDGER file logs it.

    The ledger status is `hit` when a row marks the source complete (action
    `ingested` or `skipped-duplicate-hash`), `partial` when rows log the source
    without a completion row, `miss` when no row logs it, and `absent` when
    there is no ledger file.
    """
    normalized = normalize(read_text(source, "source"))
    if not normalized:
        raise fromargs.CliError("source is empty after whitespace normalization")
    source_id = hashlib.sha256(normalized.encode("utf-8")).hexdigest()[:SOURCE_ID_LENGTH]

    ledger_text = read_ledger(ledger)
    if ledger_text is None:
        return {"source_id": source_id, "ledger": "absent", "matches": 0, "first_match": None}

    rows: list[str] = []
    status = "miss"
    for row in ledger_text.splitlines():
        fields = row_fields(row)
        if fields is None:
            continue
        row_source_id, action = fields
        if row_source_id != source_id:
            continue
        rows.append(row.strip())
        if action in COMPLETION_ACTIONS:
            status = "hit"
        elif status == "miss":
            status = "partial"
    return {
        "source_id": source_id,
        "ledger": status,
        "matches": len(rows),
        "first_match": rows[0] if rows else None,
    }


def body_lines(text: str) -> list[str]:
    """Return the lines after an optional leading `---` frontmatter block."""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return lines
    for index in range(1, len(lines)):
        if lines[index].strip() == "---":
            return lines[index + 1 :]
    return lines


def first_h1(lines: list[str]) -> str | None:
    """Return the H1 text when the first non-blank line is an H1, else None."""
    for line in lines:
        if not line.strip():
            continue
        if line.startswith("# "):
            return line[2:].strip() or None
        return None
    return None


def url_on(rest: str) -> str | None:
    """Return the URL of a Markdown link target, or the first bare URL, in REST."""
    link = MARKDOWN_LINK_TARGET.search(rest)
    if link is not None:
        start = link.end()
        if rest[start:start + 1] == "<":
            end = rest.find(">", start + 1)
            target = rest[start + 1:end].strip() if end != -1 else ""
        else:
            depth = 0
            end = start
            for char in rest[start:]:
                if char.isspace() or (char == ")" and depth == 0):
                    break
                if char == "(":
                    depth += 1
                elif char == ")":
                    depth -= 1
                end += 1
            target = rest[start:end]
        return target if "://" in target else None
    bare = BARE_URL.search(rest)
    if bare is None:
        return None
    url = bare.group(1)
    if bare.group(0).startswith("<") and rest[bare.end():].startswith(">"):
        return url
    return url.rstrip(URL_TRAILING_PUNCTUATION) or None


def canonical_url(lines: list[str]) -> str | None:
    """Return the URL on the first `Canonical source:` line outside a code fence.

    A URL anywhere else in the page does not count. A canonical line that names
    no URL (for example a local file), or a URL that cannot be parsed, gives None.
    """
    fence: str | None = None
    for line in lines:
        match = FENCE.match(line)
        if fence is None and match:
            fence = match.group(1)
            continue
        if fence is not None:
            if match and match.group(1)[0] == fence[0] and len(match.group(1)) >= len(fence):
                if not line[match.end() :].strip():
                    fence = None
            continue
        text = line.lstrip(LINE_DECORATION)
        if not text.casefold().startswith(CANONICAL_PREFIX):
            continue
        found = url_on(text[len(CANONICAL_PREFIX) :].lstrip(LINE_DECORATION))
        if found is None:
            return None
        try:
            normalize_url(found)
        except ValueError:
            return None
        return found
    return None


def normalize_url(url: str) -> str:
    """Lowercase the scheme and host, drop the fragment, and drop one trailing `/` of the path.

    Userinfo, port, path, and query keep their case and bytes.
    """
    parts = urlsplit(url.strip())
    userinfo, at, hostport = parts.netloc.rpartition("@")
    netloc = f"{userinfo}{at}{hostport.lower()}"
    path = parts.path[:-1] if parts.path.endswith("/") else parts.path
    return urlunsplit((parts.scheme.lower(), netloc, path, parts.query, ""))


def validate_sources_root(sources_dir: Path) -> None:
    if sources_dir.is_symlink():
        raise fromargs.CliError(f"cannot read linked sources directory {sources_dir}", exit_code=3)


def source_page(page: Path, sources_dir: Path) -> dict[str, str | None]:
    root = sources_dir.resolve()
    resolved = page.resolve()
    if not resolved.is_relative_to(root):
        raise fromargs.CliError(f"source page {page} is outside sources directory {sources_dir}", exit_code=3)
    lines = body_lines(read_text(resolved, "source page"))
    return {
        "path": (Path(root.name) / page.relative_to(sources_dir)).as_posix(),
        "h1": first_h1(lines),
        "canonical_url": canonical_url(lines),
    }


def source_pages(sources_dir: Path) -> list[Path]:
    """Return every source page path in sorted order; an absent directory has none."""
    validate_sources_root(sources_dir)
    if not sources_dir.exists():
        return []
    if not sources_dir.is_dir():
        raise fromargs.CliError(f"cannot read sources directory {sources_dir}: not a directory", exit_code=3)

    def scan_error(exc: OSError) -> None:
        raise unreadable(exc, sources_dir, "sources directory") from exc

    pages: list[Path] = []
    for directory, dirs, files in os.walk(sources_dir, onerror=scan_error, followlinks=False):
        for name in dirs:
            path = Path(directory) / name
            if path.is_symlink():
                raise fromargs.CliError(f"cannot scan linked sources directory {path}", exit_code=3)
        for name in files:
            path = Path(directory) / name
            if path.suffix == ".md" and path.name != "index.md" and path.is_file():
                pages.append(path)
    return sorted(pages)


def identity(pages: list[dict[str, str | None]]) -> dict[str, object]:
    status = "missing" if not pages else "unique" if len(pages) == 1 else "clash"
    return {"status": status, "pages": pages}


@app.command
def source_key(
    sources_dir: Path, *, url: str | None = None, slug: str | None = None
) -> dict[str, object]:
    """Report which SOURCES_DIR pages own a canonical URL or a slug, with no index or ranking.

    With `--url`, a page matches only when the URL on its `Canonical source:`
    line equals URL after normalization: lowercase scheme and host, no
    fragment, and no single trailing `/`. `http` and `https` stay different.
    With `--slug`, the page `<slug>.md` in SOURCES_DIR matches. Status is
    `missing` for no match, `unique` for one, and `clash` for two or more.
    With neither flag, status is `listing` and `pages` holds every source page.
    Each page is `{path, h1, canonical_url}`; `path` starts with the
    directory name, for example `sources/x.md`.
    """
    if url is not None and slug is not None:
        raise fromargs.CliError("pass --url or --slug, not both")
    if slug is not None:
        if not slug or "/" in slug or "\\" in slug or slug.startswith(".") or slug.endswith(".md"):
            raise fromargs.CliError(f"--slug must be a bare file stem such as pricing, got {slug!r}")
        validate_sources_root(sources_dir)
        page = sources_dir / f"{slug}.md"
        if page.name == "index.md" or not sources_dir.is_dir() or not page.is_file():
            return identity([])
        return identity([source_page(page, sources_dir)])
    if url is not None:
        try:
            wanted = normalize_url(url)
        except ValueError as exc:
            raise fromargs.CliError(f"--url is not a valid URL: {exc}") from exc
        if not wanted:
            raise fromargs.CliError("--url is empty")
        matches: list[dict[str, str | None]] = []
        for page in source_pages(sources_dir):
            entry = source_page(page, sources_dir)
            found = entry["canonical_url"]
            if found is not None and normalize_url(found) == wanted:
                matches.append(entry)
        return identity(matches)
    return {"status": "listing", "pages": [source_page(page, sources_dir) for page in source_pages(sources_dir)]}


def malformed(path: Path, reason: str) -> fromargs.CliError:
    return fromargs.CliError(f"malformed ground response {path}: {reason}", exit_code=3)


def ranked_paths(response_path: Path) -> list[str]:
    """Return the response's file paths, best file score first.

    Equal scores rank the lower path first, the same order in which `ground`
    sorts its `docs` keys. A file without a corpus-relative `path` keeps its
    absolute key.
    """
    try:
        response = json.loads(read_text(response_path, "ground response"))
    except json.JSONDecodeError as exc:
        raise malformed(response_path, str(exc)) from exc
    docs = response.get("docs") if isinstance(response, dict) else None
    if not isinstance(docs, dict):
        raise malformed(response_path, "no `docs` object")
    scored: list[tuple[float, str]] = []
    for key, doc in docs.items():
        if not isinstance(doc, dict):
            raise malformed(response_path, f"doc {key} is not an object")
        score = doc.get("score")
        if isinstance(score, bool) or not isinstance(score, (int, float)):
            raise malformed(response_path, f"doc {key} has no numeric `score`")
        try:
            score = float(score)
        except OverflowError as exc:
            raise malformed(response_path, f"doc {key} has an out-of-range `score`") from exc
        if not math.isfinite(score):
            raise malformed(response_path, f"doc {key} has no finite `score`")
        path = doc.get("path")
        scored.append((score, path if isinstance(path, str) and path else key))
    scored.sort(key=lambda item: (-item[0], item[1]))
    return [path for _, path in scored]


@app.command
def title_rank(ground_json: Path, *, expect: str) -> dict[str, object]:
    """Report the 1-based rank of the EXPECT page in a saved `ground` JSON response.

    GROUND_JSON holds the output of `hallouminate ground --format json`; this
    command runs no search. EXPECT is a corpus-relative path such as
    `sources/x.md`. Status is `ok` only at rank 1; otherwise `warning`, with
    rank null when the page is absent. A malformed response exits 3.
    """
    paths = ranked_paths(ground_json)
    rank = paths.index(expect) + 1 if expect in paths else None
    return {"rank": rank, "top3": paths[:TOP_RANKED], "status": "ok" if rank == 1 else "warning"}


def main() -> int:
    return app.run()


if __name__ == "__main__":
    raise SystemExit(main())
