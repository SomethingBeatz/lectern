//! Turn imported files into HTML (for reading) and Markdown (for the AI assistant).
//!
//! Word, LaTeX and Markdown go through pandoc, which turns equations into LaTeX that
//! the browser renders with KaTeX. PDFs get a quick text extraction here; Claude can
//! later transcribe them properly (see `claude.rs`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;

/// Template that keeps the document title/author (pandoc drops them from fragments).
pub const FRAGMENT_TEMPLATE: &str = "$if(title)$\n<h1 class=\"doc-main-title\">$title$</h1>\n$endif$\n$if(author)$\n<p class=\"doc-author\">$for(author)$$author$$sep$, $endfor$</p>\n$endif$\n$body$\n";

static PAGE_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<p>\s*\[\[PAGE (\d+)\]\]\s*</p>").unwrap());
static MEDIA_SRC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"src="(media/[^"]+)""#).unwrap());

/// Find pandoc: `PANDOC_PATH`, then next to this executable (the desktop app bundles
/// it there), then `tools/pandoc` (local dev), then `PATH`.
pub fn find_pandoc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PANDOC_PATH") {
        return Some(PathBuf::from(p));
    }
    let exe_name = if cfg!(windows) { "pandoc.exe" } else { "pandoc" };
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        let beside = dir.join(exe_name);
        if beside.is_file() {
            return Some(beside);
        }
    }
    let local = PathBuf::from("tools").join(exe_name);
    if local.is_file() {
        return Some(local.canonicalize().unwrap_or(local));
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|d| d.join(exe_name)).find(|p| p.is_file())
    })
}

pub struct Pandoc {
    pub path: Option<PathBuf>,
    template: PathBuf,
}

impl Pandoc {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let template = data_dir.join("fragment-template.html");
        std::fs::write(&template, FRAGMENT_TEMPLATE)?;
        Ok(Self { path: find_pandoc(), template })
    }

    fn run(&self, args: &[&str], cwd: &Path, stdin: Option<&str>) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run_bytes(args, cwd, stdin)?).into_owned())
    }

    fn run_bytes(&self, args: &[&str], cwd: &Path, stdin: Option<&str>) -> Result<Vec<u8>> {
        let pandoc = self
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("pandoc is missing. Reinstall the app, or install pandoc from pandoc.org."))?;
        let mut cmd = Command::new(pandoc);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash
        }
        let mut child = cmd.spawn().context("starting pandoc")?;
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!(if err.is_empty() { "pandoc failed".to_string() } else { err });
        }
        Ok(out.stdout)
    }

    /// Word / LaTeX / Markdown / text -> (html, markdown).
    pub fn convert(&self, src: &Path, kind: &str, doc_id: &str) -> Result<(String, String)> {
        let cwd = src.parent().context("bad path")?;
        let name = src.file_name().and_then(|n| n.to_str()).context("bad file name")?;
        let reader = match kind {
            "docx" => "docx",
            "tex" => "latex",
            _ => "markdown-raw_html", // never pass raw HTML from a file through
        };
        let template = format!("--template={}", self.template.display());
        let mut html_args = vec!["-f", reader, "-t", "html5", "--mathjax", "--wrap=none", template.as_str()];
        if kind == "docx" {
            html_args.push("--extract-media=media");
        }
        html_args.push(name);
        let html = self.run(&html_args, cwd, None)?;
        let md = self.run(&["-f", reader, "-t", "markdown-raw_html", "--wrap=none", name], cwd, None)?;
        Ok((link_media(&html, doc_id), md))
    }

    /// Study-assistant Markdown -> a Word document. Equations become real Word equations.
    pub fn markdown_to_docx(&self, md: &str, cwd: &Path) -> Result<Vec<u8>> {
        self.run_bytes(&["-f", "markdown-raw_html", "-t", "docx", "-o", "-"], cwd, Some(md))
    }

    /// Claude's Markdown transcription -> HTML, with page markers.
    pub fn markdown_to_html(&self, md: &str, cwd: &Path) -> Result<String> {
        let html = self.run(&["-f", "markdown-raw_html", "-t", "html5", "--mathjax", "--wrap=none"], cwd, Some(md))?;
        Ok(PAGE_MARK
            .replace_all(&html, r#"<div class="page-marker" data-page="$1">Page $1</div>"#)
            .into_owned())
    }
}

pub fn pdf_page_count(bytes: &[u8]) -> Result<usize> {
    Ok(lopdf::Document::load_mem(bytes)?.get_pages().len())
}

/// Quick, offline text extraction. Maths comes out imperfect; AI can fix it later.
pub fn pdf_text(bytes: &[u8]) -> Result<(String, String)> {
    // pdf-extract can panic on unusual PDFs; treat that as a normal error.
    let pages = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(bytes))
        .map_err(|_| anyhow!("couldn't read text from this PDF"))?
        .map_err(|e| anyhow!("couldn't read text from this PDF: {e}"))?;
    let mut html = String::new();
    let mut md = String::new();
    for (i, page) in pages.iter().enumerate() {
        let n = i + 1;
        html.push_str(&format!("<div class=\"page-marker\" data-page=\"{n}\">Page {n}</div>\n"));
        md.push_str(&format!("\n\n--- Page {n} ---\n\n"));
        for para in page.split("\n\n") {
            let text = para.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                continue;
            }
            html.push_str(&format!("<p>{}</p>\n", html_escape::encode_text(&text)));
            md.push_str(&text);
            md.push_str("\n\n");
        }
    }
    if pages.iter().all(|p| p.trim().is_empty()) {
        html.push_str("<p><em>No text found. This may be a scanned PDF. Use “Fix equations with AI” to read it.</em></p>");
    }
    Ok((html, md))
}

/// A PDF read from its layout: Markdown with equations rebuilt as LaTeX (see
/// `pdfmath`) and the pictures cut out of the pages (see `pdfimages`).
pub struct PdfLayout {
    pub markdown: String,
    pub has_maths: bool,
    /// Saved pictures as (page, path relative to the document folder).
    pub pictures: Vec<(usize, String)>,
}

/// Read a PDF's layout, saving its pictures under `doc_dir/media/`. `None` if the layout
/// couldn't be read; the plain extraction is used then.
pub fn pdf_layout(bytes: &[u8], doc_dir: &Path) -> Option<PdfLayout> {
    use crate::pdfmath::{PageLayout, Picture, page_has_maths, page_markdown};
    let layout = crate::pdfmath::layout(bytes)?;
    let has_text: Vec<bool> = layout.iter().map(|p: &PageLayout| !p.glyphs.is_empty()).collect();
    let images = crate::pdfimages::extract(bytes, &has_text);
    let media = doc_dir.join("media");
    let mut pictures: Vec<(usize, String)> = Vec::new();
    let mut by_page: Vec<Vec<Picture>> = layout.iter().map(|_| Vec::new()).collect();
    for (k, img) in images.into_iter().enumerate() {
        let name = format!("media/pdf-p{}-{}.png", img.page, k + 1);
        if std::fs::create_dir_all(&media).and_then(|_| std::fs::write(doc_dir.join(&name), &img.png)).is_err() {
            continue;
        }
        if let Some(list) = by_page.get_mut(img.page - 1) {
            list.push(Picture { top: img.top, bottom: img.bottom, path: name.clone() });
            pictures.push((img.page, name));
        }
    }
    let mut md = String::new();
    if has_text.iter().all(|t| !t) {
        md.push_str("*No text found: this looks like a scanned PDF, so read-aloud has nothing to read. Use “Fix equations with AI” to turn it into text.*\n\n");
    }
    for (i, page) in layout.iter().enumerate() {
        md.push_str(&format!("[[PAGE {}]]\n\n", i + 1));
        md.push_str(&page_markdown(page, &by_page[i]));
    }
    Some(PdfLayout { markdown: md, has_maths: layout.iter().any(page_has_maths), pictures })
}

/// Data for reading along on the original pages: each page's size, and every sentence
/// with its text (and equations as LaTeX) and the boxes it covers, as fractions of the
/// page (x, y from the top-left, width, height). Repeated headers and footers are marked
/// `skip`. `None` if the PDF has no text layer.
pub fn pdf_readalong(bytes: &[u8]) -> Option<serde_json::Value> {
    use hayro::kurbo::Point;
    let layout = crate::pdfmath::layout(bytes)?;
    let frames = crate::pdfimages::page_frames(bytes)?;
    if layout.iter().all(|p| p.glyphs.is_empty()) {
        return None;
    }
    struct S {
        page: usize,
        parts: Vec<crate::pdfmath::Part>,
        rects: Vec<[f64; 4]>,
        key: String,
        edge: bool,
    }
    let digits = Regex::new(r"[0-9\s]+").unwrap();
    let mut all: Vec<S> = Vec::new();
    for (i, (page, (to_page, w, h))) in layout.iter().zip(&frames).enumerate() {
        for s in crate::pdfmath::page_sentences(page) {
            let rects: Vec<[f64; 4]> = s
                .boxes
                .iter()
                .map(|b| {
                    let p0 = *to_page * Point::new(b[0], b[1]);
                    let p1 = *to_page * Point::new(b[2], b[3]);
                    let (x0, x1) = (p0.x.min(p1.x).max(0.0), p0.x.max(p1.x).min(*w));
                    let (y0, y1) = (p0.y.min(p1.y).max(0.0), p0.y.max(p1.y).min(*h));
                    // A little padding so the highlight doesn't touch the letters.
                    let pad = 1.5;
                    let (x0, y0, x1, y1) = ((x0 - pad).max(0.0), (y0 - pad).max(0.0), (x1 + pad).min(*w), (y1 + pad).min(*h));
                    [x0 / w, y0 / h, (x1 - x0) / w, (y1 - y0) / h]
                })
                .filter(|r| r[2] > 0.0 && r[3] > 0.0)
                .collect();
            if rects.is_empty() {
                continue;
            }
            let top = rects.iter().map(|r| r[1]).fold(1.0, f64::min);
            let bottom = rects.iter().map(|r| r[1] + r[3]).fold(0.0, f64::max);
            let key = digits.replace_all(&s.plain().to_lowercase(), " ").trim().to_string();
            all.push(S { page: i + 1, parts: s.parts, rects, key, edge: top < 0.1 || bottom > 0.9 });
        }
    }
    // Headers and footers: the same text near the top or bottom of many pages.
    let mut pages_with: std::collections::HashMap<&str, std::collections::HashSet<usize>> = Default::default();
    for s in all.iter().filter(|s| s.edge && !s.key.is_empty()) {
        pages_with.entry(s.key.as_str()).or_default().insert(s.page);
    }
    let many = (layout.len() / 3).max(3);
    let repeated: std::collections::HashSet<String> =
        pages_with.into_iter().filter(|(_, p)| p.len() >= many).map(|(k, _)| k.to_string()).collect();
    let sentences: Vec<_> = all
        .iter()
        .map(|s| {
            let skip = s.edge && (repeated.contains(&s.key) || s.key.is_empty());
            serde_json::json!({"page": s.page, "parts": s.parts, "rects": s.rects, "skip": skip})
        })
        .collect();
    let pages: Vec<_> = frames.iter().map(|(_, w, h)| serde_json::json!({"w": w, "h": h})).collect();
    Some(serde_json::json!({"pages": pages, "sentences": sentences}))
}

/// Point `media/...` image links in converted HTML at the document's file route.
pub fn link_media(html: &str, doc_id: &str) -> String {
    MEDIA_SRC.replace_all(html, format!(r#"src="/api/docs/{doc_id}/files/$1""#).as_str()).into_owned()
}

/// Put the PDF's pictures into an AI transcription: each page's pictures replace that
/// page's `*[Figure: …]*` descriptions in order (the description is kept below the
/// picture); pictures left over go at the end of their page.
pub fn add_pictures_to_transcript(md: &str, pictures: &[(usize, String)]) -> String {
    static PAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\[PAGE (\d+)\]\]").unwrap());
    static FIGURE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\*\[(?:Figure|Diagram|Image|Graph|Chart|Photo)[^\n]*\]\*\s*$").unwrap());
    if pictures.is_empty() {
        return md.to_string();
    }
    // Split into page sections: (page number, text).
    let mut sections: Vec<(Option<usize>, String)> = Vec::new();
    let mut last = 0;
    let mut page = None;
    for m in PAGE.captures_iter(md) {
        let whole = m.get(0).unwrap();
        sections.push((page, md[last..whole.start()].to_string()));
        page = m[1].parse().ok();
        last = whole.start();
    }
    sections.push((page, md[last..].to_string()));
    let mut out = String::new();
    for (page, text) in sections {
        let Some(n) = page else {
            out.push_str(&text);
            continue;
        };
        let mut pics = pictures.iter().filter(|(p, _)| *p == n).map(|(_, path)| path).peekable();
        let mut replaced = String::new();
        let mut end = 0;
        for f in FIGURE.find_iter(&text) {
            let Some(path) = pics.next() else { break };
            replaced.push_str(&text[end..f.start()]);
            replaced.push_str(&format!("![]({path})\n\n{}", f.as_str()));
            end = f.end();
        }
        replaced.push_str(&text[end..]);
        let rest: Vec<_> = pics.collect();
        if !rest.is_empty() {
            let trimmed = replaced.trim_end().to_string();
            replaced = trimmed;
            for path in rest {
                replaced.push_str(&format!("\n\n![]({path})"));
            }
            replaced.push_str("\n\n");
        }
        out.push_str(&replaced);
    }
    out
}

/// Render every page to PNG for services that read images rather than PDFs.
/// Pages are scaled so the longer side is about 1600 px: readable maths, modest uploads.
pub fn pdf_page_pngs(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_syntax::Pdf;
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

    let pdf = Pdf::new(bytes.to_vec()).map_err(|e| anyhow!("couldn't open this PDF for rendering: {e:?}"))?;
    let cache = RenderCache::new();
    let interpreter = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let mut pages = Vec::new();
    for page in pdf.pages().iter() {
        let (w, h) = page.render_dimensions();
        let scale = (1600.0 / w.max(h).max(1.0)).clamp(0.5, 3.0);
        let pixmap = render(page, &cache, &interpreter, &settings, &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE });
        pages.push(pixmap.into_png().map_err(|e| anyhow!("couldn't encode page image: {e:?}"))?);
    }
    Ok(pages)
}

/// Split a PDF into chunks of `per` pages: (first_page, last_page, pdf_bytes), 1-indexed.
pub fn pdf_chunks(bytes: &[u8], per: usize) -> Result<Vec<(usize, usize, Vec<u8>)>> {
    let doc = lopdf::Document::load_mem(bytes)?;
    let total = doc.get_pages().len();
    let mut chunks = Vec::new();
    let mut start = 1;
    while start <= total {
        let end = (start + per - 1).min(total);
        let mut part = doc.clone();
        let drop: Vec<u32> = (1..=total as u32).filter(|p| (*p as usize) < start || (*p as usize) > end).collect();
        part.delete_pages(&drop);
        part.prune_objects();
        part.compress();
        let mut out = Vec::new();
        part.save_to(&mut out)?;
        chunks.push((start, end, out));
        start = end + 1;
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};
    use lopdf::{Document, Object, Stream, dictionary};

    /// Build a PDF with `n` pages, each saying "Page i".
    fn sample_pdf(n: usize) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {"Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"});
        let resources_id = doc.add_object(dictionary! {"Font" => dictionary! {"F1" => font_id}});
        let mut kids = Vec::new();
        for i in 1..=n {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 24.into()]),
                    Operation::new("Td", vec![72.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal(format!("Page {i}"))]),
                    Operation::new("ET", vec![]),
                ],
            };
            let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            });
            kids.push(page_id.into());
        }
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => kids, "Count" => n as i64, "Resources" => resources_id,
        }));
        let catalog_id = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages_id});
        doc.trailer.set("Root", catalog_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn splits_pdf_into_page_chunks() {
        let pdf = sample_pdf(19);
        let chunks = pdf_chunks(&pdf, 8).unwrap();
        let ranges: Vec<_> = chunks.iter().map(|(a, b, _)| (*a, *b)).collect();
        assert_eq!(ranges, vec![(1, 8), (9, 16), (17, 19)]);
        // Each chunk is a valid PDF with the right pages in it.
        assert_eq!(pdf_page_count(&chunks[2].2).unwrap(), 3);
        let text = pdf_extract::extract_text_from_mem(&chunks[1].2).unwrap();
        assert!(text.contains("Page 9") && text.contains("Page 16") && !text.contains("Page 17"), "{text}");
    }

    #[test]
    fn extracts_text_with_page_markers() {
        let (html, md) = pdf_text(&sample_pdf(2)).unwrap();
        assert!(html.contains(r#"data-page="2""#));
        assert!(html.contains("<p>Page 1</p>"), "{html}");
        assert!(md.contains("--- Page 2 ---"));
    }

    #[test]
    fn renders_pages_to_png() {
        let pngs = pdf_page_pngs(&sample_pdf(2)).unwrap();
        assert_eq!(pngs.len(), 2);
        assert_eq!(&pngs[0][1..4], b"PNG");
    }

    #[test]
    fn puts_pictures_into_ai_transcripts() {
        let md = "[[PAGE 1]]\n\nIntro\n\n*[Figure: a graph]*\n\nMore\n\n[[PAGE 2]]\n\nText";
        let pics = vec![(1, "media/a.png".to_string()), (2, "media/b.png".to_string()), (2, "media/c.png".to_string())];
        let out = add_pictures_to_transcript(md, &pics);
        assert!(out.contains("![](media/a.png)\n\n*[Figure: a graph]*"), "{out}");
        assert!(out.ends_with("Text\n\n![](media/b.png)\n\n![](media/c.png)\n\n"), "{out}");
    }

    #[test]
    fn rejects_garbage_pdf() {
        assert!(pdf_text(b"not a pdf").is_err());
    }
}
