//! Downloads made from the study assistant: an answer or a whole conversation as a Word
//! or Markdown file, or flashcards as a CSV for Anki and Quizlet.
//!
//! The interface asks for a file with a normal request (so errors can be shown), then
//! fetches it with a plain link marked as an attachment, which every browser and the
//! desktop window save as a download.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

/// How long a prepared file can be fetched, and how many are kept at once.
const KEEP: Duration = Duration::from_secs(10 * 60);
const MAX_READY: usize = 20;

pub struct Ready {
    pub name: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
    made: Instant,
}

#[derive(Default)]
pub struct Exports {
    ready: std::sync::Mutex<Vec<(String, Ready)>>,
}

impl Exports {
    /// Keep a file for a while; returns the id to fetch it with.
    pub fn put(&self, name: String, mime: &'static str, bytes: Vec<u8>) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut ready = self.ready.lock().unwrap();
        ready.retain(|(_, r)| r.made.elapsed() < KEEP);
        if ready.len() >= MAX_READY {
            ready.remove(0);
        }
        ready.push((id.clone(), Ready { name, mime, bytes, made: Instant::now() }));
        id
    }

    pub fn get(&self, id: &str) -> Option<(String, &'static str, Vec<u8>)> {
        let ready = self.ready.lock().unwrap();
        ready
            .iter()
            .find(|(k, r)| k == id && r.made.elapsed() < KEEP)
            .map(|(_, r)| (r.name.clone(), r.mime, r.bytes.clone()))
    }
}

/// What a file can be made as: (extension, media type).
pub fn format(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "docx" => Some(("docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document")),
        "md" => Some(("md", "text/markdown; charset=utf-8")),
        "csv" => Some(("csv", "text/csv; charset=utf-8")),
        _ => None,
    }
}

/// A safe file name from a title: no path or control characters, not too long.
pub fn file_name(title: &str, ext: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { ' ' } else { c })
        .collect();
    let mut stem = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    stem = stem.trim_matches(|c: char| c == '.' || c.is_whitespace()).chars().take(80).collect::<String>().trim_end().to_string();
    if stem.is_empty() {
        stem = "Lectern".into();
    }
    format!("{stem}.{ext}")
}

/// `Content-Disposition` for a download, with a plain fallback name for old clients.
pub fn disposition(name: &str) -> String {
    let plain: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '%' || c == ' ' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

/// A heading that starts the answers of a mock paper or worksheet.
static ANSWERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^#{1,6}[ \t]*[*_]*(mark scheme|answers|answer key|solutions|worked solutions)\b").unwrap()
});

/// In Word, start the answers on a new page so the questions can be printed on their own.
pub fn answers_on_new_page(md: &str) -> String {
    const BREAK: &str = "```{=openxml}\n<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>\n```\n\n";
    match ANSWERS.find(md) {
        Some(m) if m.start() > 0 => format!("{}{BREAK}{}", &md[..m.start()], &md[m.start()..]),
        _ => md.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_safe_file_names() {
        assert_eq!(file_name("Make 10 flashcards: waves/optics?", "csv"), "Make 10 flashcards waves optics.csv");
        assert_eq!(file_name("../../etc/passwd", "md"), "etc passwd.md");
        assert_eq!(file_name("  \n ", "docx"), "Lectern.docx");
        assert_eq!(file_name(&"a".repeat(200), "md").len(), 83);
    }

    #[test]
    fn names_downloads_for_every_browser() {
        assert_eq!(disposition("Mock paper – waves.docx"), "attachment; filename=\"Mock paper _ waves.docx\"; filename*=UTF-8''Mock%20paper%20%E2%80%93%20waves.docx");
    }

    #[test]
    fn starts_the_mark_scheme_on_a_new_page() {
        let md = "# Mock paper\n\n1. Define speed. [1 mark]\n\n## Mark scheme\n\n1. Distance per unit time.";
        let out = answers_on_new_page(md);
        assert!(out.contains("w:type=\"page\"/></w:r></w:p>\n```\n\n## Mark scheme"));
        assert!(out.starts_with("# Mock paper"));
        assert_eq!(answers_on_new_page("No answers here."), "No answers here.");
    }

    #[test]
    fn keeps_files_for_a_while() {
        let ex = Exports::default();
        let id = ex.put("a.md".into(), "text/markdown", b"hi".to_vec());
        assert_eq!(ex.get(&id).unwrap().2, b"hi");
        assert!(ex.get("nope").is_none());
        for _ in 0..MAX_READY {
            ex.put("b.md".into(), "text/markdown", vec![]);
        }
        assert!(ex.get(&id).is_none(), "the oldest file makes room");
    }
}
