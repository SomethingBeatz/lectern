//! Saved study-assistant conversations, one JSON file each in `<data>/chats/`.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::storage::valid_id;

/// The most conversations kept; older ones are removed when a new one is saved.
const MAX_CHATS: usize = 500;

#[derive(Serialize, Deserialize, Clone)]
pub struct Chat {
    #[serde(default)]
    pub id: String,
    pub title: String,
    /// Seconds since 1970.
    #[serde(default)]
    pub created: f64,
    #[serde(default)]
    pub updated: f64,
    /// Names of the documents it was about (they may have been deleted since).
    #[serde(default)]
    pub docs: Vec<String>,
    /// The messages as the interface shows and sends them (role, content, plus display extras).
    pub messages: Vec<Value>,
}

/// What the history list shows.
#[derive(Serialize)]
pub struct Summary {
    pub id: String,
    pub title: String,
    pub updated: f64,
    pub docs: Vec<String>,
    pub count: usize,
}

pub struct Chats {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl Chats {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Chats { dir, lock: Mutex::new(()) })
    }

    fn path(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.json")))
    }

    fn read(&self, path: &std::path::Path) -> Option<Chat> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub async fn list(&self) -> Vec<Summary> {
        let _g = self.lock.lock().await;
        let mut out: Vec<Summary> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| self.read(&e.path()))
            .map(|c| Summary { count: c.messages.len(), id: c.id, title: c.title, updated: c.updated, docs: c.docs })
            .collect();
        out.sort_by(|a, b| b.updated.total_cmp(&a.updated));
        out
    }

    pub async fn get(&self, id: &str) -> Option<Chat> {
        let _g = self.lock.lock().await;
        self.read(&self.path(id)?)
    }

    /// Save a conversation (new or updated). Returns false for a bad id.
    pub async fn save(&self, id: &str, mut chat: Chat) -> Result<bool> {
        let Some(path) = self.path(id) else { return Ok(false) };
        let _g = self.lock.lock().await;
        let now = crate::storage::now();
        chat.id = id.to_string();
        chat.created = self.read(&path).map(|old| old.created).unwrap_or(now);
        chat.updated = now;
        chat.title = chat.title.chars().take(120).collect();
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&chat)?)?;
        std::fs::rename(&tmp, &path)?;
        drop(_g);
        self.trim().await;
        Ok(true)
    }

    pub async fn delete(&self, id: &str) -> bool {
        let Some(path) = self.path(id) else { return false };
        let _g = self.lock.lock().await;
        std::fs::remove_file(path).is_ok()
    }

    async fn trim(&self) {
        let list = self.list().await;
        for old in list.iter().skip(MAX_CHATS) {
            self.delete(&old.id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chat(title: &str) -> Chat {
        Chat { id: String::new(), title: title.into(), created: 0.0, updated: 0.0, docs: vec!["Notes".into()], messages: vec![json!({"role": "user", "content": "Hi"})] }
    }

    #[tokio::test]
    async fn saves_lists_and_deletes_chats() {
        let dir = std::env::temp_dir().join(format!("lectern-chats-{}", uuid::Uuid::new_v4().simple()));
        let chats = Chats::open(dir.clone()).unwrap();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        assert!(chats.save(&a, chat("First")).await.unwrap());
        assert!(chats.save(&b, chat("Second")).await.unwrap());
        assert!(!chats.save("../escape", chat("Bad")).await.unwrap());
        let list = chats.list().await;
        assert_eq!(list.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Second", "First"]);
        // Saving again keeps when it was started and moves it to the top.
        let created = chats.get(&a).await.unwrap().created;
        chats.save(&a, chat("First, continued")).await.unwrap();
        let again = chats.get(&a).await.unwrap();
        assert_eq!(again.created, created);
        assert_eq!(chats.list().await[0].title, "First, continued");
        assert!(chats.delete(&b).await);
        assert_eq!(chats.list().await.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
