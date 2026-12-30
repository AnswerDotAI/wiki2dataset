use mdhtml::Document;
mod cleanup;
#[cfg(feature = "python")] mod python;
mod roles;
mod stages;

pub use cleanup::{TemplateAction, TemplateInfo, TemplateLookup, clean};
pub use roles::TemplateRoles;
pub use stages::{Article, BuildSummary, Chunk, OperationCount, cache_page_props, dataset, disambiguation_ids, stage1, stage2};

#[derive(Clone, Debug, PartialEq)]
pub struct Converted { pub md: String, pub warnings: Vec<String> }

pub(crate) fn convert_document(source: &str, templates: &dyn TemplateLookup) -> Option<Document> {
    let mut document = mdhtml::parse_wikitext(source);
    clean(&mut document, templates).then_some(document)
}

pub(crate) fn render_article(document: Document, target_words: Option<usize>) -> (Converted, Vec<mdhtml::MdChunkRange>) {
    let (md, ranges) = match target_words {
        Some(n) => mdhtml::document_chunk_ranges_structural(&document, n), None => (mdhtml::render_gfm(&document), Vec::new())
    };
    let warnings = document.diagnostics.iter().map(ToString::to_string).collect();
    (Converted { md, warnings }, ranges)
}

pub(crate) fn article_ranges(title: &str, ranges: Vec<mdhtml::MdChunkRange>) -> impl Iterator<Item = mdhtml::MdChunkRange> {
    let document = Document {
        blocks: vec![mdhtml::Block::Heading { level: 1, attrs: mdhtml::Attr::default(), children: vec![mdhtml::Inline::Text(title.into())], number: None }],
        ..Document::default() };
    let heading = mdhtml::render_gfm(&document) + "\n";
    ranges.into_iter().enumerate().map(move |(i, mut chunk)| {
        if i == 0 { chunk.start = mdhtml::ChunkStart::Heading(1); }
        chunk.prefix = format!("{heading}{}", chunk.prefix);
        chunk
    })
}

/// Convert and fully clean one article; short/non-content articles return None.
pub fn convert_wikitext(source: &str, templates: &dyn TemplateLookup) -> Option<Converted> {
    convert_document(source, templates).map(|doc| render_article(doc, None).0)
}
