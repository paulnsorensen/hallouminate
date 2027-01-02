# Code embedding selection

Keep Snowflake Arctic-S as the document baseline. Trial a general encoder that also knows code before adopting a specialist. [Research: Can embeddings find steel threads and domain models better than grep?](sources/code-embeddings-steel-thread-retrieval.md) finds that a code specialist can improve candidate recall on large repositories without demonstrating a complete execution path. These are experiment candidates, not new supported models.

## Why code encoders behave differently from general embeddings

Both kinds of encoder turn the query and each candidate into vectors. Training brings related examples closer and pushes mismatches apart. General training can include code; code training emphasizes pairs such as descriptions and implementations, related snippets, or issues and changed definitions. The difference is the learning target and data, not a new search operation.

[Qwen’s example](https://huggingface.co/Qwen/Qwen3-Embedding-0.6B) instructs the query, pools the last token, normalizes and scores by dot product. [Jina](https://jina.ai/news/jina-code-embeddings-sota-code-retrieval-at-0-5b-and-1-5b/) uses a coder backbone and task-specific inputs. Match the model’s templates and pooling. Equal width does not mean compatible vectors: rebuild both sides for each model.

## Local models to compare with Snowflake

The current 384-dimensional choices are Snowflake Arctic-S, BGE-small-en-v1.5 and multilingual E5-small (`README.md:332-365`). Ordinary Rust, Python and TypeScript extensions are not indexed by the document format selector (`crates/hallouminate-domain/src/indexer/format.rs:246-260`). Swapping an encoder alone will not add source search.

1. Try Qwen3-Embedding-0.6B first for mixed documents and code. Its card lists Apache 2.0, 32K context and widths 32–1,024. Test 384 against full width; runtime support and quality at 384 are unverified.
2. Where weight terms permit, compare [Jina Code 0.5B](https://jina.ai/models/jina-code-embeddings-0.5b). The card lists CC-BY-NC-4.0 and 64/128/256/512/896 dimensions, not 384. Do not assume a drop-in replacement.
3. Reserve [Voyage Code 4 versus Voyage 4](https://docs.voyageai.com/docs/embeddings) for an explicitly approved hosted test. It changes where source is processed.

## What would justify switching?

Candidate recall only measures discovery. A semantic query might find `ContentKey` without knowing its name; exact search can then follow callers. Neither similarity nor an identifier hit proves which branch ran. Use the [agent grep control](agent-grep-control.md) to measure the behavior, along with cold build cost, update cost and warm latency.

_Source: research/code-embeddings-steel-thread-retrieval/code-embeddings-steel-thread-retrieval.md · Updated: 2027-01-01 · Supersedes: —_
