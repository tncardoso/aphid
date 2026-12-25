use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace(String);

impl Default for Namespace {
    fn default() -> Self {
        Self("default".to_owned())
    }
}

impl FromStr for Namespace {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
        if raw.is_empty() || raw.len() > 64 || !raw.chars().all(valid) {
            bail!("a namespace has 1 to 64 characters from a-z, 0-9, - and _");
        }
        Ok(Self(raw.to_owned()))
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where the memory of one namespace is on disk.
#[derive(Debug, Clone)]
pub struct Location {
    dir: PathBuf,
    namespace: Namespace,
}

impl Location {
    pub fn new(dir: PathBuf, namespace: Namespace) -> Self {
        Self { dir, namespace }
    }

    pub fn from_env(namespace: Namespace) -> Result<Self> {
        let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let dir = if let Some(dir) = var("METAPHID_DIR") {
            PathBuf::from(dir)
        } else if let Some(dir) = var("XDG_DATA_HOME") {
            PathBuf::from(dir).join("metaphid")
        } else {
            let home = var("HOME").context("HOME is not set")?;
            PathBuf::from(home).join(".local/share/metaphid")
        };
        Ok(Self::new(std::path::absolute(dir)?, namespace))
    }

    pub fn with_namespace(&self, namespace: Namespace) -> Self {
        Self::new(self.dir.clone(), namespace)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    pub fn database(&self) -> PathBuf {
        self.dir.join(format!("{}.db", self.namespace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_names_that_are_safe_as_files() {
        for good in ["default", "a", "work_2-x", &"n".repeat(64)] {
            assert!(good.parse::<Namespace>().is_ok(), "{good}");
        }
        for bad in ["", "A", "a/b", "..", "a b", "é", &"n".repeat(65)] {
            assert!(bad.parse::<Namespace>().is_err(), "{bad}");
        }
    }
}
