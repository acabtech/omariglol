//! Saved script snippets: the script library.
//!
//! A snippet is a named piece of Python that a user runs again later, the way
//! a shell history entry can be named and replayed. The library is plain JSON
//! on disk, one file per snippet, mirroring [`WorkspaceManager`]:
//!
//! * [`SnippetLibrary::with_dir`] persists to a directory; [`new`] keeps
//!   everything in memory (tests, the daemon).
//! * Names are unique and non-empty, so a snippet can always be addressed by
//!   name as well as by id.
//! * Loading skips corrupt files instead of failing entirely, so one bad
//!   snippet cannot hide the rest.
//!
//! [`WorkspaceManager`]: crate::WorkspaceManager
//! [`new`]: SnippetLibrary::new

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::workspace::now_millis;

/// A saved snippet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    /// Stable id (`snip-<millis>-<counter>`), also the file name.
    pub id: String,
    /// Unique display name.
    pub name: String,
    /// Optional one-line description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The Python source.
    pub code: String,
    /// Creation time in milliseconds since the epoch.
    pub created_ms: u64,
    /// Last edit time in milliseconds since the epoch.
    pub updated_ms: u64,
}

impl Snippet {
    /// True when `name_or_id` addresses this snippet.
    pub fn matches(&self, name_or_id: &str) -> bool {
        self.name == name_or_id || self.id == name_or_id
    }
}

fn generate_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("snip-{}-{n}", now_millis())
}

/// A collection of saved snippets, optionally persisted to a directory.
#[derive(Debug, Default)]
pub struct SnippetLibrary {
    snippets: Vec<Snippet>,
    dir: Option<PathBuf>,
}

impl SnippetLibrary {
    /// An in-memory library with no persistence.
    pub fn new() -> Self {
        Self::default()
    }

    /// A library that persists snippets as JSON files in `dir`.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            snippets: Vec::new(),
            dir: Some(dir.into()),
        }
    }

    /// The user's snippet directory: `~/.config/omariglol/snippets`.
    pub fn default_dir() -> PathBuf {
        match std::env::var("HOME") {
            Ok(home) => PathBuf::from(home).join(".config/omariglol/snippets"),
            Err(_) => PathBuf::from("omariglol-snippets"),
        }
    }

    /// Load the user's library from [`default_dir`](Self::default_dir).
    pub fn open_default() -> Result<Self> {
        let mut library = Self::with_dir(Self::default_dir());
        library.load_all()?;
        Ok(library)
    }

    /// The directory snippets are persisted to, if any.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// All snippets, in creation order.
    pub fn list(&self) -> &[Snippet] {
        &self.snippets
    }

    /// Find a snippet by id or exact name.
    pub fn get(&self, name_or_id: &str) -> Option<&Snippet> {
        self.snippets.iter().find(|s| s.matches(name_or_id))
    }

    /// Find a snippet by id or exact name, mutably.
    pub fn get_mut(&mut self, name_or_id: &str) -> Option<&mut Snippet> {
        self.snippets.iter_mut().find(|s| s.matches(name_or_id))
    }

    /// Add a snippet and persist it.
    ///
    /// Rejects an empty name or code, and a name that is already in use.
    pub fn add(&mut self, name: impl Into<String>, code: impl Into<String>) -> Result<String> {
        let name = name.into().trim().to_string();
        if name.is_empty() {
            return Err(Error::Other("snippet name cannot be empty".to_string()));
        }
        if self.get(&name).is_some() {
            return Err(Error::Other(format!(
                "a snippet named '{name}' already exists"
            )));
        }
        let code = code.into();
        if code.trim().is_empty() {
            return Err(Error::Other("snippet code cannot be empty".to_string()));
        }
        let now = now_millis();
        let snippet = Snippet {
            id: generate_id(),
            name,
            description: None,
            code,
            created_ms: now,
            updated_ms: now,
        };
        let id = snippet.id.clone();
        self.snippets.push(snippet);
        self.save(&id)?;
        Ok(id)
    }

    /// Replace a snippet's code and persist it.
    pub fn update_code(&mut self, name_or_id: &str, code: impl Into<String>) -> Result<()> {
        let code = code.into();
        if code.trim().is_empty() {
            return Err(Error::Other("snippet code cannot be empty".to_string()));
        }
        let snippet = self
            .get_mut(name_or_id)
            .ok_or_else(|| Error::Other(format!("no snippet '{name_or_id}'")))?;
        snippet.code = code;
        snippet.updated_ms = now_millis();
        let id = snippet.id.clone();
        self.save(&id)
    }

    /// Set or clear a snippet's description and persist it.
    pub fn set_description(&mut self, name_or_id: &str, description: Option<String>) -> Result<()> {
        let snippet = self
            .get_mut(name_or_id)
            .ok_or_else(|| Error::Other(format!("no snippet '{name_or_id}'")))?;
        snippet.description = description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        snippet.updated_ms = now_millis();
        let id = snippet.id.clone();
        self.save(&id)
    }

    /// Rename a snippet and persist it. The new name must be unique and
    /// non-empty.
    pub fn rename(&mut self, name_or_id: &str, new_name: impl Into<String>) -> Result<()> {
        let new_name = new_name.into().trim().to_string();
        if new_name.is_empty() {
            return Err(Error::Other("snippet name cannot be empty".to_string()));
        }
        let id = self
            .get(name_or_id)
            .ok_or_else(|| Error::Other(format!("no snippet '{name_or_id}'")))?
            .id
            .clone();
        if self
            .snippets
            .iter()
            .any(|s| s.id != id && s.name == new_name)
        {
            return Err(Error::Other(format!(
                "a snippet named '{new_name}' already exists"
            )));
        }
        let snippet = self.get_mut(&id).expect("resolved above");
        snippet.name = new_name;
        snippet.updated_ms = now_millis();
        self.save(&id)
    }

    /// Remove a snippet by id or name, deleting its file too.
    ///
    /// Returns whether anything was removed.
    pub fn remove(&mut self, name_or_id: &str) -> Result<bool> {
        let Some(index) = self.snippets.iter().position(|s| s.matches(name_or_id)) else {
            return Ok(false);
        };
        let snippet = self.snippets.remove(index);
        if let Some(dir) = &self.dir {
            let path = dir.join(format!("{}.json", snippet.id));
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        Ok(true)
    }

    /// Persist one snippet, if the library has a directory.
    pub fn save(&self, id: &str) -> Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let Some(snippet) = self.snippets.iter().find(|s| s.id == id) else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{id}.json"));
        let json = serde_json::to_string_pretty(snippet)
            .map_err(|e| Error::Other(format!("cannot encode snippet {id}: {e}")))?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// Persist every snippet, if the library has a directory.
    pub fn save_all(&self) -> Result<()> {
        for snippet in &self.snippets {
            self.save(&snippet.id)?;
        }
        Ok(())
    }

    /// Load every snippet from the configured directory.
    ///
    /// Unreadable or malformed files are skipped rather than failing the whole
    /// load. Snippets already in memory are kept; a file whose id is already
    /// loaded is skipped.
    pub fn load_all(&mut self) -> Result<usize> {
        let Some(dir) = self.dir.clone() else {
            return Ok(0);
        };
        if !dir.exists() {
            return Ok(0);
        }
        let mut loaded = 0;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(snippet) = serde_json::from_str::<Snippet>(&text) else {
                continue;
            };
            if self.snippets.iter().any(|s| s.id == snippet.id) {
                continue;
            }
            self.snippets.push(snippet);
            loaded += 1;
        }
        // Directory order is arbitrary; keep the stable creation order.
        self.snippets.sort_by_key(|s| (s.created_ms, s.id.clone()));
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omariglol-snippets-{tag}-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn test_add_list_get() {
        let mut library = SnippetLibrary::new();
        let id = library.add("blink", "print('hi')").unwrap();
        assert_eq!(library.list().len(), 1);
        assert_eq!(library.get("blink").unwrap().id, id);
        assert_eq!(library.get(&id).unwrap().name, "blink");
        assert!(library.get("nope").is_none());
    }

    #[test]
    fn test_add_validates() {
        let mut library = SnippetLibrary::new();
        assert!(library.add("  ", "print(1)").is_err());
        assert!(library.add("empty", "   ").is_err());
        library.add("dup", "print(1)").unwrap();
        // Names are unique.
        assert!(library.add("dup", "print(2)").is_err());
        assert_eq!(library.list().len(), 1);
    }

    #[test]
    fn test_update_rename_description() {
        let mut library = SnippetLibrary::new();
        library.add("one", "print(1)").unwrap();
        library.add("two", "print(2)").unwrap();

        library.update_code("one", "print(10)").unwrap();
        assert_eq!(library.get("one").unwrap().code, "print(10)");
        assert!(library.update_code("one", "  ").is_err());
        assert!(library.update_code("missing", "x").is_err());

        library.rename("one", "uno").unwrap();
        assert!(library.get("uno").is_some());
        assert!(library.get("one").is_none());
        // Renaming onto an existing name is rejected.
        assert!(library.rename("uno", "two").is_err());
        assert!(library.rename("uno", "  ").is_err());

        library
            .set_description("uno", Some(" first ".to_string()))
            .unwrap();
        assert_eq!(
            library.get("uno").unwrap().description.as_deref(),
            Some("first")
        );
        library
            .set_description("uno", Some("  ".to_string()))
            .unwrap();
        assert!(library.get("uno").unwrap().description.is_none());
    }

    #[test]
    fn test_remove() {
        let mut library = SnippetLibrary::new();
        library.add("gone", "pass").unwrap();
        assert!(library.remove("gone").unwrap());
        assert!(library.list().is_empty());
        assert!(!library.remove("gone").unwrap());
    }

    #[test]
    fn test_persistence_round_trip() {
        let dir = temp_dir("roundtrip");
        let mut library = SnippetLibrary::with_dir(&dir);
        let id = library.add("saved", "print('saved')").unwrap();
        library
            .set_description("saved", Some("a demo".to_string()))
            .unwrap();

        let mut reloaded = SnippetLibrary::with_dir(&dir);
        assert_eq!(reloaded.load_all().unwrap(), 1);
        let snippet = reloaded.get("saved").unwrap();
        assert_eq!(snippet.id, id);
        assert_eq!(snippet.code, "print('saved')");
        assert_eq!(snippet.description.as_deref(), Some("a demo"));

        // Removing deletes the file as well as the entry.
        assert!(reloaded.remove("saved").unwrap());
        assert!(!dir.join(format!("{id}.json")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_skips_corrupt_and_duplicate() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.json"), "{not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        let mut library = SnippetLibrary::with_dir(&dir);
        library.add("good", "pass").unwrap();
        // Saving the good one to disk, then loading must not duplicate it.
        assert_eq!(library.load_all().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
