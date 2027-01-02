# Whole-file retrieval experiment

Can a second search find evidence outside the files Ground returns? This
[offline prototype](../scripts/whole_file.py) compares Ground, whole-file
SQLite FTS5 BM25, and a combination of both. It does not change the daemon,
the [production evaluation](README.md), or the default ranking.

## Run it

Use Python 3.12 or later with SQLite FTS5. The unit tests create their own
files. They need no daemon, model or download.

```sh
python3 -B -m unittest scripts.test_whole_file -v
```

For a live question, point `SNAPSHOT` at the **same** flat directory of UTF-8
`.txt` files used by the indexed corpus `fresh`. Use a private corpus with
embeddings off to isolate lexical search. Keep it fixed during the run.
The script checks returned paths and corpus names, not file contents or
snapshot identity. Do not mix corpora, labels or answer keys into this directory.

```sh
hallouminate ground --corpus fresh --format json --top-files 50 \
  --chunks-per-file 1 --snippet-chars 80 -- "$QUESTION" |
  python3 scripts/whole_file.py "$SNAPSHOT" fresh
```

For a batch, pipe one compact Ground JSON response per line to the same
script with `--jsonl`. It builds the in-memory index once and emits one
result per line, in input order. Keep the query IDs alongside the input.
Discard the batch if the command fails or the result count is wrong.
For example, stale hits or a query warning invalidate the comparison.
The output includes queries and snippets. Treat it as corpus data.

## Read the output

- `ground`: up to 50 paths, ordered by descending Ground score, then filename.
- `whole`: BM25 over **all** files, not a rerank of the Ground list. Take
  distinct lowercased ASCII alphanumeric query terms of length two or more,
  drop the script's stop words and OR the quoted terms. Take the first 50
  by FTS5 rank, then filename. No usable terms means no extra hits.
- `mixed`: keep Ground's first five files in place. Order the rest of the
  union by the sum of `1 / (60 + rank)` over the lists where the file occurs.
  Ranks start at zero in each original list. Break ties by filename. Stop at
  50 unique files, without padding.
- `evidence`: in mixed order, keep each Ground document unchanged. For a
  new file, emit its path, source `fts5` and a 20-token snippet. These
  snippets are not Ground chunks or scores.

## FreshStack YOLO pilot

The original run used the embedded-ripgrep prototype on `df42db89`, no
embeddings, and SQLite 3.53.1. It predates this wrapper. To repeat the
experiment on a new build, use the October 2024 YOLO splits:

1. [Corpus](https://huggingface.co/datasets/freshstack/corpus-oct-2024)
   revision `069f66dc323e163b48b10d08408d282733d4393b`. Map string `_id`
   to `text` (last row wins). Sort by string ID and write each text as
   `00000.txt`, `00001.txt`, etc. Keep the ID mapping outside the corpus.
2. [Questions](https://huggingface.co/datasets/freshstack/queries-oct-2024/blob/main/README.md)
   revision `023ac3a14caf9d6ebb13d01adcfb8fa05e5a9630`. Sort by string
   `query_id`. Search for `query_title` + one space + `query_text`.
3. Freeze all three rankings before reading judgments. Map paths back to
   document IDs and use the [FreshStack evaluator](https://github.com/fresh-stack/freshstack/blob/main/README.md)
   at `a1c8c45bb8e6b0d5ec2b61852977b67207f0c9d4`. For each question,
   count the fraction of its facts supported by at least one of the first
   20 files. Average these fractions, not the raw fact counts.

Across 57 questions, 198 facts and 27,207 documents, coverage at 20 was
41.26% for Ground, 42.46% for BM25 and 43.13% for the combination.
Against Ground, the combination improved six questions, tied 49 and
regressed on two. The difference was **+1.87 percentage points**, with a
paired 95% bootstrap interval of **−5.26 to +8.27** (resample questions
10,000 times, seed 20270101). This does not establish an improvement.

The first five files cannot improve by design when Ground returns at
least five. File coverage does not measure snippet quality or whether
an agent can complete a task. A matched [agent grep control](../.hallouminate/wiki/agent-grep-control.md)
is a separate experiment.
