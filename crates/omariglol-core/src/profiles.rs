//! Data-driven instrument profiles.
//!
//! The compiled driver table in [`crate::driver`] covers the instrument
//! families the project ships. This database extends it from data: a profile
//! is a JSON document describing an instrument by `*IDN?` prefix, giving it a
//! type and a named command surface. Profiles are loaded from
//! `~/.config/omariglol/profiles/*.json`, so a new instrument can be described
//! without rebuilding the app.
//!
//! Lookup is by longest matching prefix, and a later-loaded profile wins a tie
//! ([`ProfileDatabase::find_by_idn`]), so a user profile can specialise a
//! broader built-in one. Corrupt files are skipped, never fatal.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::driver::{DriverCommand, InstrumentType};
use crate::error::{Error, Result};

/// One named operation in a data-driven profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCommand {
    /// Operation name, e.g. `measure_frequency`.
    pub name: String,
    /// The SCPI command or query it maps to.
    pub scpi: String,
    /// True when the command returns a response.
    #[serde(default)]
    pub query: bool,
    /// Short human description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Command group, e.g. `measure`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
}

impl ProfileCommand {
    /// Convert to the driver command the rest of the platform uses.
    pub fn to_driver_command(&self) -> DriverCommand {
        DriverCommand {
            name: self.name.clone(),
            scpi: self.scpi.clone(),
            query: self.query,
            description: self.description.clone(),
            group: self.group.clone(),
        }
    }
}

/// A data-driven instrument profile.
///
/// ```json
/// {
///   "name": "Acme Scope",
///   "manufacturer": "Acme",
///   "idn_prefixes": ["ACME,ASCOPE"],
///   "instrument_type": "oscilloscope",
///   "commands": [
///     { "name": "run", "scpi": ":RUN", "query": false },
///     { "name": "idn", "scpi": "*IDN?", "query": true }
///   ]
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentProfile {
    /// Unique display name.
    pub name: String,
    /// Vendor label.
    #[serde(default)]
    pub manufacturer: String,
    /// `*IDN?` prefixes; the profile matches when the IDN starts with one.
    pub idn_prefixes: Vec<String>,
    /// The instrument class this profile describes.
    pub instrument_type: InstrumentType,
    /// The named operations it exposes.
    #[serde(default)]
    pub commands: Vec<ProfileCommand>,
    /// Free-form notes shown with the profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl InstrumentProfile {
    /// The length of the longest prefix matching `idn`, if any.
    ///
    /// Matching is case-insensitive, mirroring the compiled driver table.
    pub fn best_prefix_len(&self, idn: &str) -> Option<usize> {
        let upper = idn.trim().to_ascii_uppercase();
        self.idn_prefixes
            .iter()
            .map(|prefix| prefix.trim().to_ascii_uppercase())
            .filter(|prefix| !prefix.is_empty() && upper.starts_with(prefix.as_str()))
            .map(|prefix| prefix.len())
            .max()
    }

    /// True when `idn` selects this profile.
    pub fn matches(&self, idn: &str) -> bool {
        self.best_prefix_len(idn).is_some()
    }

    /// The command surface as driver commands.
    pub fn driver_commands(&self) -> Vec<DriverCommand> {
        self.commands
            .iter()
            .map(ProfileCommand::to_driver_command)
            .collect()
    }

    /// Reject a profile that could never be used or saved unambiguously.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::Other("profile name cannot be empty".to_string()));
        }
        if self.idn_prefixes.is_empty() {
            return Err(Error::Other(format!(
                "profile '{}' needs at least one *IDN? prefix",
                self.name
            )));
        }
        if self
            .idn_prefixes
            .iter()
            .any(|prefix| prefix.trim().is_empty())
        {
            return Err(Error::Other(format!(
                "profile '{}' has an empty *IDN? prefix",
                self.name
            )));
        }
        let mut seen = std::collections::HashSet::new();
        for command in &self.commands {
            if command.name.trim().is_empty() || command.scpi.trim().is_empty() {
                return Err(Error::Other(format!(
                    "profile '{}' has a command with an empty name or SCPI string",
                    self.name
                )));
            }
            if !seen.insert(command.name.as_str()) {
                return Err(Error::Other(format!(
                    "profile '{}' repeats the command name '{}'",
                    self.name, command.name
                )));
            }
        }
        Ok(())
    }
}

/// A filesystem-safe file stem for a profile name.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// The user's instrument profiles, optionally persisted to disk.
#[derive(Debug, Default)]
pub struct ProfileDatabase {
    profiles: Vec<InstrumentProfile>,
    dir: Option<PathBuf>,
}

impl ProfileDatabase {
    /// An in-memory database with no persistence.
    pub fn new() -> Self {
        Self::default()
    }

    /// A database that persists profiles as JSON files in `dir`.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            profiles: Vec::new(),
            dir: Some(dir.into()),
        }
    }

    /// The user's profile directory: `~/.config/omariglol/profiles`.
    pub fn default_dir() -> PathBuf {
        match std::env::var("HOME") {
            Ok(home) => PathBuf::from(home).join(".config/omariglol/profiles"),
            Err(_) => PathBuf::from("omariglol-profiles"),
        }
    }

    /// Load the user's database from [`default_dir`](Self::default_dir).
    pub fn open_default() -> Result<Self> {
        let mut database = Self::with_dir(Self::default_dir());
        database.load_all()?;
        Ok(database)
    }

    /// The directory profiles are persisted to, if any.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// All loaded profiles, sorted by name.
    pub fn list(&self) -> &[InstrumentProfile] {
        &self.profiles
    }

    /// Find a profile by exact name.
    pub fn get(&self, name: &str) -> Option<&InstrumentProfile> {
        self.profiles.iter().find(|profile| profile.name == name)
    }

    /// The profile matching `idn`, preferring the longest prefix.
    ///
    /// Ties go to the later profile in the list, which is how a user profile
    /// overrides a broader one it was loaded after.
    pub fn find_by_idn(&self, idn: &str) -> Option<&InstrumentProfile> {
        self.profiles
            .iter()
            .filter_map(|profile| profile.best_prefix_len(idn).map(|len| (len, profile)))
            .max_by_key(|(len, _)| *len)
            .map(|(_, profile)| profile)
    }

    /// Add a profile, validate it and persist it.
    ///
    /// The name and its file slug must both be unique, so two profiles can
    /// never overwrite each other on disk.
    pub fn add(&mut self, profile: InstrumentProfile) -> Result<()> {
        profile.validate()?;
        if self
            .profiles
            .iter()
            .any(|existing| existing.name == profile.name)
        {
            return Err(Error::Other(format!(
                "a profile named '{}' already exists",
                profile.name
            )));
        }
        let stem = slug(&profile.name);
        if stem.is_empty() {
            return Err(Error::Other(format!(
                "profile name '{}' has no letters or digits to make a file name",
                profile.name
            )));
        }
        if self
            .profiles
            .iter()
            .any(|existing| slug(&existing.name) == stem)
        {
            return Err(Error::Other(format!(
                "another profile already uses the file name '{stem}.json'"
            )));
        }
        let name = profile.name.clone();
        self.profiles.push(profile);
        self.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        self.save(&name)?;
        Ok(())
    }

    /// Remove a profile by name, deleting its file.
    ///
    /// Returns whether anything was removed.
    pub fn remove(&mut self, name: &str) -> Result<bool> {
        let Some(index) = self
            .profiles
            .iter()
            .position(|profile| profile.name == name)
        else {
            return Ok(false);
        };
        let profile = self.profiles.remove(index);
        if let Some(dir) = &self.dir {
            let path = dir.join(format!("{}.json", slug(&profile.name)));
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        Ok(true)
    }

    /// Persist one profile, if the database has a directory.
    pub fn save(&self, name: &str) -> Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let Some(profile) = self.get(name) else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.json", slug(&profile.name)));
        let json = serde_json::to_string_pretty(profile)
            .map_err(|error| Error::Other(format!("cannot encode profile '{name}': {error}")))?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// Load every profile from the configured directory.
    ///
    /// Unreadable, malformed or invalid files are skipped, as are duplicates
    /// of an already loaded name.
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
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(profile) = serde_json::from_str::<InstrumentProfile>(&text) else {
                continue;
            };
            if profile.validate().is_err()
                || self
                    .profiles
                    .iter()
                    .any(|existing| existing.name == profile.name)
            {
                continue;
            }
            self.profiles.push(profile);
            loaded += 1;
        }
        self.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, prefix: &str) -> InstrumentProfile {
        InstrumentProfile {
            name: name.to_string(),
            manufacturer: "Acme".to_string(),
            idn_prefixes: vec![prefix.to_string()],
            instrument_type: InstrumentType::Oscilloscope,
            commands: vec![ProfileCommand {
                name: "run".to_string(),
                scpi: ":RUN".to_string(),
                query: false,
                description: "start acquisition".to_string(),
                group: "acquire".to_string(),
            }],
            notes: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omariglol-profiles-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn test_validate_rejects_unusable_profiles() {
        let mut bad = profile("x", "ACME");
        bad.name = "  ".to_string();
        assert!(bad.validate().is_err());

        let mut bad = profile("x", "ACME");
        bad.idn_prefixes.clear();
        assert!(bad.validate().is_err());

        let bad = profile("x", "  ");
        assert!(bad.validate().is_err());

        let mut bad = profile("x", "ACME");
        bad.commands[0].scpi = String::new();
        assert!(bad.validate().is_err());

        let mut bad = profile("x", "ACME");
        bad.commands.push(bad.commands[0].clone());
        assert!(bad.validate().is_err());

        assert!(profile("good", "ACME").validate().is_ok());
    }

    #[test]
    fn test_matches_case_insensitively() {
        let profile = profile("Acme Scope", "ACME,ASCOPE");
        assert!(profile.matches("acme,ascope,1,2.0"));
        assert!(profile.matches("  ACME,ASCOPE "));
        assert!(!profile.matches("OTHER,THING"));
        assert_eq!(profile.best_prefix_len("ACME,ASCOPE"), Some(11));
    }

    #[test]
    fn test_driver_commands_conversion() {
        let commands = profile("x", "ACME").driver_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "run");
        assert_eq!(commands[0].scpi, ":RUN");
        assert!(!commands[0].query);
        assert_eq!(commands[0].group, "acquire");
        assert_eq!(commands[0].description, "start acquisition");
    }

    #[test]
    fn test_find_by_idn_prefers_longest_prefix() {
        let mut database = ProfileDatabase::new();
        database.add(profile("Broad", "ACME")).unwrap();
        database.add(profile("Specific", "ACME,ASCOPE")).unwrap();
        assert_eq!(database.find_by_idn("ACME,OTHER,1").unwrap().name, "Broad");
        assert_eq!(
            database.find_by_idn("ACME,ASCOPE,1").unwrap().name,
            "Specific"
        );
        assert!(database.find_by_idn("NOPE").is_none());
    }

    #[test]
    fn test_add_list_get_remove() {
        let mut database = ProfileDatabase::new();
        database.add(profile("One", "ACME")).unwrap();
        assert_eq!(database.list().len(), 1);
        assert_eq!(database.get("One").unwrap().name, "One");
        assert!(database.get("Two").is_none());
        // A duplicate name is rejected.
        assert!(database.add(profile("One", "OTHER")).is_err());
        // Names that slugify to the same file stem are rejected.
        assert!(database.add(profile("one!", "OTHER")).is_err());
        assert!(database.remove("One").unwrap());
        assert!(!database.remove("One").unwrap());
        assert!(database.list().is_empty());
    }

    #[test]
    fn test_persistence_round_trip() {
        let dir = temp_dir("roundtrip");
        let mut database = ProfileDatabase::with_dir(&dir);
        database.add(profile("Acme Scope", "ACME")).unwrap();
        assert_eq!(database.list().len(), 1);

        let mut reloaded = ProfileDatabase::with_dir(&dir);
        assert_eq!(reloaded.load_all().unwrap(), 1);
        assert_eq!(reloaded.get("Acme Scope").unwrap().idn_prefixes, ["ACME"]);

        // Removing deletes the file too.
        assert!(reloaded.remove("Acme Scope").unwrap());
        assert!(!dir.join("acme-scope.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_skips_corrupt_invalid_and_duplicate() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.json"), "{not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        // Valid JSON, invalid profile (no prefixes).
        let mut invalid = profile("Invalid", "ACME");
        invalid.idn_prefixes.clear();
        std::fs::write(
            dir.join("invalid.json"),
            serde_json::to_string(&invalid).unwrap(),
        )
        .unwrap();
        // The same name twice.
        std::fs::write(
            dir.join("dup-a.json"),
            serde_json::to_string(&profile("Dup", "ACME")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("dup-b.json"),
            serde_json::to_string(&profile("Dup", "OTHER")).unwrap(),
        )
        .unwrap();

        let mut database = ProfileDatabase::with_dir(&dir);
        assert_eq!(database.load_all().unwrap(), 1);
        assert_eq!(database.list()[0].name, "Dup");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
