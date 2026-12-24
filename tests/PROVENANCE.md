# Native integration-test fixtures

`fixtures/corpus-v1/` and `goldens/lint_report.json` come from the
[legacy Python repository at `1da7ffdd`](https://github.com/qdgiang/knowbox-python/tree/1da7ffdd70b10d53295199ac8777612c8d90d49b).
The corpus is copied byte-for-byte. The lint golden differs in the wording of
the summary-length warning.

`goldens/index_build.txt` and `goldens/search_ranking.json` pin the format that
Knowbox 1.8 introduced. A separate script computed them from the corpus: the
topic map from the frontmatter, and the ranking from SQLite's `bm25()` over the
two FTS5 tables, merged by rank. The legacy ranking was then compared with the
new one. All 18 queries keep every legacy result in the same relative order, and
11 of them add notes that contain only some of the words. The first result
differs for one query, `usr local bin`, where a title with "binds" now precedes
the path note.

The search golden contains ranked note IDs only; SQLite scores and snippets are
intentionally not frozen because they are SQLite-version details. Do not
regenerate either golden from the CLI's own output. Compute the expected values
separately and review each query whose first result changes.
