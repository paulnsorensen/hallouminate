use std::path::PathBuf;

use hallouminate_daemon::GroundRequest;
use hallouminate_domain::footnotes::FootnoteMode;
use hallouminate_domain::ground::{Format, GroundGroupBy, GroundMatch, GroundOutput};

#[derive(Debug, Default, Clone)]
pub struct GroundArgs {
    pub query: String,
    pub corpus: Option<String>,
    pub format: Format,
    pub snippet_chars: Option<usize>,
    pub top_files: Option<usize>,
    pub chunks_per_file: Option<usize>,
    pub limit: Option<usize>,
    pub match_mode: GroundMatch,
    pub group_by: GroundGroupBy,
    pub output: GroundOutput,
    pub config: Option<PathBuf>,
    /// Optional daemon socket override. Mirrors `HALLOUMINATE_SOCKET` so
    /// test fixtures can pin the socket per-test without env mutation.
    pub socket: Option<PathBuf>,
}

impl GroundArgs {
    pub(super) fn into_request(self) -> GroundRequest {
        GroundRequest {
            query: self.query,
            corpus: self.corpus,
            top_files: self.top_files,
            chunks_per_file: self.chunks_per_file,
            limit: self.limit,
            snippet_chars: self.snippet_chars,
            footnote_mode: FootnoteMode::Include,
            match_mode: self.match_mode,
            group_by: self.group_by,
            output: self.output,
        }
    }
}
