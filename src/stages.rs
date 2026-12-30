use crate::{TemplateRoles, article_ranges, convert_document, render_article};
use anyhow::{Context, Result, ensure};
use fbz::{DecodeOptions, Reader as FbzReader};
use mdhtml::{Block, Document, Inline, Operation, TableEntry};
use quick_xml::events::Event;
use quick_xml::{Reader, escape};
use rayon::prelude::*;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{File, create_dir_all};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::mem;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

#[derive(Clone, Debug, Default)]
struct Page { page_id: u64, revision_id: Option<u64>, title: String, timestamp: Option<String>, namespace: i64, redirect: bool, wikitext: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Article {
    pub article_id: u64, pub page_id: u64, pub revision_id: Option<u64>, pub title: String, pub timestamp: Option<String>, pub md: String,
    pub warnings: Vec<String>
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Chunk {
    pub article_id: u64, pub chunk_id: usize, pub start_byte: usize, pub byte_len: usize, pub prefix_md: String, pub start_kind: String, pub word_count: usize
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperationCount { pub op: String, pub name: String, pub pages: usize }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildSummary { pub articles: usize, pub chunks: usize, pub remaining_operations: Vec<OperationCount> }

// `ok` operations are intentional, readable passthroughs rather than missing cleanup.
const OK_OPERATIONS: [(&str, &str); 1] = [("mediawiki:function", "expr")];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field { None, Title, Namespace, PageId, RevisionId, Timestamp, Wikitext }

struct Pages { reader: Reader<Box<dyn BufRead>>, buffer: Vec<u8> }

impl Pages {
    fn open(path: &Path) -> Result<Self> {
        let input: Box<dyn BufRead> = Box::new(BufReader::new(open_input(path)?));
        let mut reader = Reader::from_reader(input);
        reader.config_mut().expand_empty_elements = true;
        Ok(Self { reader, buffer: Vec::new() })
    }

    fn read_page(&mut self) -> Result<Option<Page>> {
        let mut page = Page::default();
        let mut field = Field::None;
        let mut text = String::new();
        let mut revision_depth = 0usize;
        loop {
            self.buffer.clear();
            match self.reader.read_event_into(&mut self.buffer)? {
                Event::Start(event) => {
                    let name = event.local_name();
                    field = match (revision_depth, name.as_ref()) {
                        (_, b"page") => { page = Page::default(); Field::None } (0, b"redirect") => { page.redirect = true; Field::None }
                        (0, b"title") => Field::Title, (0, b"ns") => Field::Namespace, (0, b"id") => Field::PageId, (1, b"id") => Field::RevisionId,
                        (1, b"timestamp") => Field::Timestamp, (1.., b"text") => Field::Wikitext, _ => Field::None
                    };
                    text.clear();
                    if name.as_ref() == b"revision" || revision_depth > 0 { revision_depth += 1; }
                }
                Event::Text(event) if field != Field::None => text.push_str(&event.xml_content()?),
                Event::CData(event) if field != Field::None => text.push_str(&event.xml_content()?),
                Event::GeneralRef(event) if field != Field::None => {
                    if let Some(ch) = event.resolve_char_ref()? { text.push(ch); } else {
                        let name = event.decode()?;
                        text.push_str(escape::resolve_xml_entity(&name).with_context(|| format!("unknown XML entity &{name};"))?);
                    }
                }
                Event::End(event) => {
                    if event.local_name().as_ref() == b"page" { return Ok(Some(page)); }
                    revision_depth = revision_depth.saturating_sub(1);
                    match field {
                        Field::Title => page.title = mem::take(&mut text), Field::Namespace => page.namespace = text.parse().unwrap_or(-1),
                        Field::PageId => page.page_id = text.parse().unwrap_or(0), Field::RevisionId => page.revision_id = text.parse().ok(),
                        Field::Timestamp => page.timestamp = Some(mem::take(&mut text)), Field::Wikitext => page.wikitext = mem::take(&mut text),
                        Field::None => {}
                    }
                    field = Field::None;
                }
                Event::Eof => return Ok(None),
                _ => {}
            }
        }
    }
}

fn decode_options() -> DecodeOptions {
    let threads = env::var("FBZ_NUM_THREADS").ok().and_then(|value| value.parse().ok()).unwrap_or(4);
    DecodeOptions { threads, ..Default::default() }
}

fn open_input(path: &Path) -> Result<Box<dyn Read>> {
    if path.extension().is_some_and(|extension| extension == "bz2" || extension == "gz") { Ok(Box::new(FbzReader::open(path, decode_options())?)) }
    else { Ok(Box::new(File::open(path).with_context(|| format!("opening {}", path.display()))?)) }
}

impl Iterator for Pages {
    type Item = Result<Page>;
    fn next(&mut self) -> Option<Self::Item> { self.read_page().transpose() }
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..].windows(needle.len()).position(|window| window == needle).map(|at| at + from)
}

fn scan_disambiguation_ids(path: impl AsRef<Path>) -> Result<HashSet<u64>> {
    const NEEDLE: &[u8] = b",'disambiguation',";
    let mut input = open_input(path.as_ref())?;
    let mut found = HashSet::new();
    let mut carry = Vec::new();
    let mut chunk = vec![0; 1 << 20];
    loop {
        let read = input.read(&mut chunk)?;
        if read == 0 { break; }
        let mut data = mem::take(&mut carry);
        data.extend_from_slice(&chunk[..read]);
        let mut at = 0;
        while let Some(hit) = find(&data, NEEDLE, at) {
            let mut start = hit;
            while start > 0 && data[start - 1].is_ascii_digit() { start -= 1; }
            if start > 0 && data[start - 1] == b'(' { if let Ok(id) = std::str::from_utf8(&data[start..hit]).unwrap_or("").parse() { found.insert(id); } }
            at = hit + NEEDLE.len();
        }
        carry = data[data.len().saturating_sub(128)..].to_vec();
    }
    Ok(found)
}

pub fn cache_page_props(source: impl AsRef<Path>, metadata: impl AsRef<Path>) -> Result<usize> {
    let ids = scan_disambiguation_ids(source)?;
    let mut db = Connection::open(metadata.as_ref()).with_context(|| format!("opening metadata {}", metadata.as_ref().display()))?;
    let transaction = db.transaction()?;
    transaction.execute_batch("CREATE TABLE IF NOT EXISTS disambiguation(page_id INTEGER PRIMARY KEY); DELETE FROM disambiguation;")?;
    {
        let mut insert = transaction.prepare("INSERT INTO disambiguation VALUES (?)")?;
        for id in &ids { insert.execute([*id as i64])?; }
    }
    transaction.commit()?;
    Ok(ids.len())
}

pub fn disambiguation_ids(metadata: impl AsRef<Path>) -> Result<HashSet<u64>> {
    let db = Connection::open_with_flags(metadata.as_ref(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening metadata {}", metadata.as_ref().display()))?;
    let mut query = db.prepare("SELECT page_id FROM disambiguation")?;
    Ok(query.query_map([], |row| row.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().map(|id| id as u64).collect())
}

fn atomic(path: &Path) -> Result<NamedTempFile> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    create_dir_all(parent)?;
    NamedTempFile::new_in(parent).map_err(Into::into)
}

fn audit_inlines(items: &[Inline], templates: &TemplateRoles, out: &mut Vec<(String, String)>) {
    for item in items {
        if let Inline::Operation(operation) = item { audit_operation(operation, templates, out); }
        else if let Some(children) = item.children() { audit_inlines(children, templates, out); }
    }
}

fn audit_operation(operation: &Operation, templates: &TemplateRoles, out: &mut Vec<(String, String)>) {
    if let Some(key) = operation_key(operation, templates) { out.push(key) }
    for arg in &operation.args { audit_blocks(&arg.content, templates, out) }
}

fn literal(items: &[Inline]) -> Option<String> {
    let mut out = String::new();
    for item in items {
        match item { Inline::Text(text) => out.push_str(text), Inline::SoftBreak | Inline::HardBreak => out.push(' '), _ => return None }
    }
    Some(out.trim().to_lowercase())
}

fn operation_key(operation: &Operation, templates: &TemplateRoles) -> Option<(String, String)> {
    let op = format!("{}:{}", operation.syntax, operation.action).to_lowercase();
    let mut name = operation.name.trim().replace('_', " ").to_lowercase();
    if op == "mediawiki:function" && name == "tag"
        && let Some(tag) = operation.args.first().and_then(|arg| crate::cleanup::inline_content(&arg.content)).and_then(literal) {
            name = format!("tag:{tag}");
        }
    if OK_OPERATIONS.contains(&(op.as_str(), name.as_str())) { return None; }
    if op == "mediawiki:transclude" { name = templates.audit_template(&operation.name)?; }
    Some((op, name))
}

fn audit_blocks(blocks: &[Block], templates: &TemplateRoles, out: &mut Vec<(String, String)>) {
    for block in blocks {
        match block {
            Block::Plain { children } | Block::Paragraph { children, .. } | Block::Heading { children, .. } => audit_inlines(children, templates, out),
            Block::BlockQuote { children, .. } | Block::Div { children, .. } => audit_blocks(children, templates, out),
            Block::List { items, .. } => { for item in items { audit_blocks(&item.blocks, templates, out) } }
            Block::DefinitionList { items, .. } => {
                for item in items {
                    for term in &item.terms { audit_inlines(&term.inlines, templates, out) }
                    for definition in &item.definitions { audit_blocks(definition, templates, out) }
                }
            }
            Block::Table { head, rows, foot, caption, .. } => {
                audit_inlines(caption, templates, out);
                for entry in head.iter().chain(rows).chain(foot) {
                    match entry {
                        TableEntry::Row(row) => { for cell in &row.cells { audit_blocks(&cell.content, templates, out) } }
                        TableEntry::Operation(operation) => audit_operation(operation, templates, out),
                    }
                }
            }
            Block::Figure { caption, body, .. } => {
                audit_inlines(caption, templates, out);
                audit_blocks(body, templates, out);
            }
            _ => {}
        }
    }
}

fn audit(document: &Document, templates: &TemplateRoles) -> Vec<(String, String)> {
    let mut out = Vec::new();
    audit_blocks(&document.blocks, templates, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

fn summary(articles: usize, chunks: usize, page_counts: HashMap<(String, String), usize>) -> BuildSummary {
    let mut remaining_operations: Vec<_> = page_counts.into_iter().map(|((op, name), pages)| OperationCount { op, name, pages }).collect();
    remaining_operations.sort_by(|a, b| b.pages.cmp(&a.pages).then_with(|| a.op.cmp(&b.op)).then_with(|| a.name.cmp(&b.name)));
    remaining_operations.truncate(30);
    BuildSummary { articles, chunks, remaining_operations }
}

pub fn stage1(xml: impl AsRef<Path>, dest: impl AsRef<Path>, metadata: impl AsRef<Path>, min_bytes: usize, limit: Option<usize>) -> Result<BuildSummary> {
    build(xml.as_ref(), dest.as_ref(), metadata.as_ref(), min_bytes, limit, None)
}

fn chunks(article: &Article, ranges: Vec<mdhtml::MdChunkRange>) -> impl Iterator<Item = Chunk> {
    article_ranges(&article.title, ranges).enumerate().map(move |(chunk_id, chunk)| {
        let word_count = chunk.prefix.split_whitespace().count() + article.md[chunk.range.clone()].split_whitespace().count();
        Chunk { article_id: article.article_id, chunk_id, start_byte: chunk.range.start, byte_len: chunk.range.len(), prefix_md: chunk.prefix,
            start_kind: chunk.start.as_str(), word_count }
    })
}

struct Prepared { article: Article, ranges: Vec<mdhtml::MdChunkRange>, operations: Vec<(String, String)> }

fn prepare(page: Page, templates: &TemplateRoles, target_words: Option<usize>) -> Option<Prepared> {
    let document = convert_document(&page.wikitext, templates)?;
    let operations = audit(&document, templates);
    let (converted, ranges) = render_article(document, target_words);
    let article = Article { article_id: 0, page_id: page.page_id, revision_id: page.revision_id, title: page.title, timestamp: page.timestamp, md: converted.md,
        warnings: converted.warnings };
    Some(Prepared { article, ranges, operations })
}

pub fn stage2(src: impl AsRef<Path>, dest: impl AsRef<Path>, target_words: usize, batch_size: usize) -> Result<usize> {
    ensure!(target_words > 0 && batch_size > 0, "target_words and batch_size must be positive");
    let input = BufReader::new(File::open(src.as_ref())?);
    let mut tmp = atomic(dest.as_ref())?;
    let mut count = 0;
    {
        let mut out = BufWriter::new(tmp.as_file_mut());
        let mut batch = Vec::with_capacity(batch_size);
        for line in input.lines() {
            batch.push(serde_json::from_str::<Article>(&line?)?);
            if batch.len() == batch_size { count += write_chunks(&mut out, mem::take(&mut batch), target_words)?; }
        }
        if !batch.is_empty() { count += write_chunks(&mut out, batch, target_words)?; }
        out.flush()?;
    }
    tmp.persist(dest.as_ref()).map_err(|error| error.error)?;
    Ok(count)
}

fn write_chunks(out: &mut impl Write, articles: Vec<Article>, target_words: usize) -> Result<usize> {
    let options = mdhtml::Options { math: mdhtml::MathMode::Dollars, ..Default::default() };
    let chunks: Vec<_> = articles.par_iter().flat_map_iter(|article| {
        let ranges = mdhtml::md_chunk_ranges_structural(&article.md, target_words, &options);
        chunks(article, ranges)
    }).collect();
    for chunk in &chunks { write_row(out, chunk)?; }
    Ok(chunks.len())
}

#[allow(clippy::too_many_arguments)]
pub fn dataset(
    xml: impl AsRef<Path>, articles: impl AsRef<Path>, chunks: impl AsRef<Path>, metadata: impl AsRef<Path>, min_bytes: usize, limit: Option<usize>,
    target_words: usize) -> Result<BuildSummary> {
    ensure!(target_words > 0, "target_words must be positive");
    let mut tmp = atomic(chunks.as_ref())?;
    let result = build(xml.as_ref(), articles.as_ref(), metadata.as_ref(), min_bytes, limit, Some((tmp.as_file_mut(), target_words)))?;
    tmp.persist(chunks.as_ref()).map_err(|error| error.error)?;
    Ok(result)
}

fn write_row(out: &mut impl Write, row: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, row)?;
    out.write_all(b"\n")?;
    Ok(())
}

fn build(xml: &Path, dest: &Path, metadata: &Path, min_bytes: usize, limit: Option<usize>, chunk_target: Option<(&mut File, usize)>) -> Result<BuildSummary> {
    let templates = TemplateRoles::open(metadata)?;
    let disambiguation = disambiguation_ids(metadata)?;
    let mut pages = Pages::open(xml)?.filter(|row| match row {
        Ok(p) => p.namespace == 0 && !p.redirect && !disambiguation.contains(&p.page_id) && p.wikitext.len() >= min_bytes, Err(_) => true
    });
    let limit = limit.unwrap_or(usize::MAX);
    let target_words = chunk_target.as_ref().map(|(_, n)| *n);
    let mut chunk_out = chunk_target.map(|(file, _)| BufWriter::new(file));
    let mut out = BufWriter::new(atomic(dest)?);
    let mut page_counts = HashMap::new();
    let (mut count, mut chunk_count) = (0, 0);
    let started = Instant::now();
    let mut reported = started;
    while count < limit {
        let batch = pages.by_ref().take(256).collect::<Result<Vec<_>>>()?;
        if batch.is_empty() { break; }
        let prepared: Vec<_> = batch.into_par_iter().filter_map(|page| prepare(page, &templates, target_words)).collect();
        for mut item in prepared.into_iter().take(limit - count) {
            item.article.article_id = count as u64;
            write_row(&mut out, &item.article)?;
            for key in item.operations { *page_counts.entry(key).or_insert(0) += 1; }
            if let Some(chunk_out) = &mut chunk_out {
                for chunk in chunks(&item.article, item.ranges) {
                    write_row(chunk_out, &chunk)?;
                    chunk_count += 1;
                }
            }
            count += 1;
        }
        if reported.elapsed() >= Duration::from_secs(30) {
            eprintln!("Processed {count} articles ({:.0}/s)", count as f64 / started.elapsed().as_secs_f64());
            reported = Instant::now();
        }
    }
    eprintln!("Processed {count} articles in {:.1}s ({:.0}/s)", started.elapsed().as_secs_f64(), count as f64 / started.elapsed().as_secs_f64());
    if let Some(mut chunks) = chunk_out { chunks.flush()?; }
    out.into_inner()?.persist(dest).map_err(|error| error.error)?;
    Ok(summary(count, chunk_count, page_counts))
}
