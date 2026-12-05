//! The document library on disk: one folder per document holding the original file,
//! `meta.json`, and the converted `content.html` / `content.md`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub name: String,
    pub filename: String,
    /// File name of the original inside the document folder, e.g. `original.pdf`.
    pub file: String,
    /// pdf | docx | tex | md | txt
    pub kind: String,
    /// converting | ready | error
    pub status: String,
    pub created: f64,
    /// pandoc | pdf-text | ai
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub pages: Option<usize>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub enhancing: bool,
    #[serde(default)]
    pub progress: Option<Progress>,
    #[serde(default)]
    pub enhance_error: Option<String>,
}

pub struct Library {
    root: PathBuf,
    lock: Mutex<()>,
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Library {
    pub fn open(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(Self { root, lock: Mutex::new(()) })
    }

    /// The folder for a document, if the id is well-formed and the document exists.
    pub fn dir(&self, id: &str) -> Option<PathBuf> {
        if !valid_id(id) {
            return None;
        }
        let d = self.root.join(id);
        d.join("meta.json").exists().then_some(d)
    }

    pub fn new_dir(&self, id: &str) -> Result<PathBuf> {
        let d = self.root.join(id);
        std::fs::create_dir_all(&d)?;
        Ok(d)
    }

    fn read_at(dir: &Path) -> Result<Meta> {
        let text = std::fs::read_to_string(dir.join("meta.json"))?;
        Ok(serde_json::from_str(&text)?)
    }

    fn write_at(dir: &Path, meta: &Meta) -> Result<()> {
        let tmp = dir.join("meta.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
        std::fs::rename(tmp, dir.join("meta.json"))?;
        Ok(())
    }

    pub fn read(&self, id: &str) -> Result<Meta> {
        let dir = self.dir(id).context("no such document")?;
        Self::read_at(&dir)
    }

    pub fn create(&self, meta: &Meta) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        Self::write_at(&self.root.join(&meta.id), meta)
    }

    /// Read-modify-write a document's metadata atomically.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Meta)) -> Result<Meta> {
        let _g = self.lock.lock().unwrap();
        let dir = self.dir(id).context("no such document")?;
        let mut meta = Self::read_at(&dir)?;
        f(&mut meta);
        Self::write_at(&dir, &meta)?;
        Ok(meta)
    }

    pub fn list(&self) -> Vec<Meta> {
        let mut docs: Vec<Meta> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Self::read_at(&e.path()).ok())
            .collect();
        docs.sort_by(|a, b| b.created.total_cmp(&a.created));
        docs
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let dir = self.dir(id).context("no such document")?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
