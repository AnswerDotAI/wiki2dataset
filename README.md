# wiki2dataset

You can run metadata collection, article conversion and chunking as separate Python stages or CLI commands. `dataset` writes both outputs in one pass over the cleaned articles. `all` refreshes template metadata first.

```bash
python -m scripts.wiki2dataset articles --xml pages.xml --articles articles.jsonl --metadata enwiki-templates.sqlite
python -m scripts.wiki2dataset chunks --articles articles.jsonl --chunks chunks.jsonl
python -m scripts.wiki2dataset dataset --xml pages.xml --articles articles.jsonl --chunks chunks.jsonl --metadata enwiki-templates.sqlite
python -m scripts.wiki2dataset all --xml pages.xml --articles articles.jsonl --chunks chunks.jsonl --page-props page_props.sql --wiki enwiki
```

Stage 1 stores each filtered article as GitHub Markdown in the `md` field. Standalone stage 2 parses that text in batches of 128 articles with dollar math enabled. The combined command takes block boundaries directly from the exporter without reparsing the Markdown. Both index the exact UTF-8 bytes stored in `md`. Their chunk boundaries can differ. For example, a table and its caption are a single block during export but can be separate blocks in the stored Markdown.

Each chunk records `article_id`, `chunk_id`, UTF-8 `start_byte` and `byte_len`, heading `prefix_md`, `start_kind`, and `word_count`. Article records alone carry parser warnings and Wikimedia provenance. Stage 1 and combined builds return their row counts plus remaining semantic operations ranked by the number of distinct articles containing each operation and name.

```python
def materialize(article, chunk):
    body = article["md"].encode()
    start = chunk["start_byte"]
    return chunk["prefix_md"] + body[start:start+chunk["byte_len"]].decode()
```

The wikitext importer in `mdhtml` produces a Rust `Document`. This package cleans it using semantic `mediawiki:*` operations and template-role metadata. It audits the remaining operations before writing GitHub Markdown. The audit distinguishes operations such as `mediawiki:function` and `mediawiki:transclude`, excluding transclusions classified as `ok`. Unresolved operations and raw wikitext appear as code. Complex tables that the importer cannot represent structurally become visible text with their recognized content available to cleanup.

The Python API exposes the combined converter and the two dataset stages separately:

```python
from wiki2dataset import WikiConverter, build_articles, build_chunks, build_dataset

converter = WikiConverter("enwiki-templates.sqlite")
md, warnings = converter.wiki2md(wikitext)
results = converter.wiki2md_batch(wikitexts)  # parallel Rust batch
articles_and_chunks = converter.wiki2dataset_batch([(title, wikitext), ...])
```

Template/category metadata comes directly from Wikimedia Enterprise's Template and Category namespace snapshots. Authenticate once using the credentials in `WIKIMEDIA_EMAIL` and `WIKIMEDIA_PASS`; access and refresh tokens are stored in `~/.secrets` and refreshed automatically:

```bash
python -m scripts.wiki_db auth
python -m scripts.wiki_db acquire --wiki enwiki
python -m scripts.wiki_db refresh --wiki enwiki --page-props page_props.sql
python -m scripts.wiki_db roles --wiki enwiki
```

`acquire` freezes and downloads the latest completed Wikimedia article and `page_props` dumps plus matching Template and Category snapshots. Downloads are resumable and verified against their published checksums. `refresh` downloads the two Enterprise namespaces to `data/{wiki}` by default, then builds `{wiki}-templates.sqlite` there. Pass `--snapshot-dir` to use another directory or `--workers` to change concurrency. `download` only fetches the Enterprise chunks; `build` rebuilds SQLite from the completed manifests, while `roles` quickly rematerializes cleanup policy from an existing database. Duplicate snapshot records are resolved by highest revision identifier. The SQLite file contains canonical pages, inbound redirects, category edges, source licences, build metadata, source versions, and disambiguation page IDs. The compressed `page_props` dump is scanned once while building metadata rather than during every dataset run; `wiki_db page_props` refreshes only that table.

`TemplateDB` provides redirect-aware template source, categories, bounded ancestor categories, semantic roles, and wrapper information. `inspect()` also reports plausible name/category rules with their affected-template count and representative members, so role decisions include their blast radius. Role policy is declarative. It uses direct categories and explicitly configured one-parent ancestry rather than recursively traversing Wikipedia's cyclic organizational graph; templates whose transcluded body wraps a sidebar, infobox, or navigation template inherit that role:

```python
from wiki2dataset import TemplateDB

templates = TemplateDB("enwiki-templates.sqlite")
templates.template("Worldpop")
```

The default categories identify hatnotes, navigation boxes, sidebars, infoboxes, citations, maintenance, sister-project, external-link, and authority-control templates. Passing an explicit role-to-category mapping replaces these defaults.

The Stage 1 filter keeps namespace-0, non-redirect pages of at least 250 UTF-8 bytes and excludes pages carrying the `disambiguation` page property. `limit` is applied after all filters, so `limit=100` means the first 100 retained articles. Records contain dense `article_id`, page and revision ids, title, timestamp, `md`, and conversion warnings. The single cleanup policy removes non-article sections and role-classified templates, resolves known semantic and presentational templates, unwraps ordinary wiki links, and discards articles whose pre-cleanup paragraph text is under 60 characters or which become empty during cleanup.

Hugging Face packaging converts both JSONL relations to Zstandard-compressed Parquet, writes a dataset card and provenance manifest, and shards files at roughly 500 MB:

```python
from wiki2dataset.hf import build_hf_dataset

build_hf_dataset(xml, metadata, dest, wiki="simplewiki", dump_date="20260801")
```

The corresponding `hf-build` and `hf-package` CLI stages keep article and chunk JSONL in a persistent data directory, so packaging can be retried without repeating conversion. `hf` runs both stages; `--threads` limits the Rust worker pool.

With the conventional `data/{wiki}` layout, the CLI discovers the pages XML and metadata and writes to `data/hf/{wiki}-build` and `data/hf/{wiki}`:

```bash
python -m scripts.wiki2dataset hf-build --wiki enwiki --threads 12
python -m scripts.wiki2dataset hf-package --wiki enwiki --dump-date 20260801
```

`--path` changes the data root. Individual path arguments remain available as overrides.

The complete monthly release flow acquires frozen sources, builds both datasets, uploads each through a Hugging Face pull request, verifies its exact file set, and then merges it:

```bash
python -m scripts.monthly --path data --workers 12
```

Remote jobs should keep `--path` on fast local storage and can use `--checkpoint hf://buckets/<namespace>/wiki2dataset` for persistence. Reusable sources and metadata are restored at startup and checkpointed before dataset processing; generated dataset files are published rather than duplicated in the checkpoint bucket.

Set `limit=10_000` for the default-skipped local integration test. Generated datasets belong in an ignored data directory rather than this source repository.
