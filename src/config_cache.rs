use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::tailwind;

pub(crate) const OXFMT_CONFIGS: &[&str] = &[".oxfmtrc.json", ".oxfmtrc.jsonc"];
pub(crate) const MAGO_CONFIGS: &[&str] = &["mago.toml"];
pub(crate) const TAILWIND_CONFIGS: &[&str] = &[
    "tailwind.config.js",
    "tailwind.config.cjs",
    "tailwind.config.mjs",
    "tailwind.config.json",
];

/// Shares configuration file lookups between formatters.
///
/// Use one cache for a single formatting run over many templates. Files that
/// change after they were first read are not reloaded.
#[derive(Default)]
pub struct ConfigCache {
    nearest: Mutex<HashMap<&'static str, HashMap<PathBuf, Option<PathBuf>>>>,
    sources: Mutex<HashMap<PathBuf, Arc<str>>>,
    tailwind: Mutex<HashMap<PathBuf, Option<tailwind::Config>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ConfigCache {
    /// Find the closest ancestor directory of `path` that holds one of `filenames`.
    pub(crate) fn nearest(
        &self,
        path: &Path,
        filenames: &'static [&'static str],
    ) -> io::Result<Option<PathBuf>> {
        let mut searched = Vec::new();
        let mut found = None;
        for directory in path.ancestors().skip(1) {
            if let Some(cached) = locked(&self.nearest)
                .get(filenames[0])
                .and_then(|directories| directories.get(directory))
            {
                found = cached.clone();
                break;
            }
            searched.push(directory);
            if let Some(config) = first_existing(directory, filenames)? {
                found = Some(config);
                break;
            }
        }
        let mut nearest = locked(&self.nearest);
        let directories = nearest.entry(filenames[0]).or_default();
        for directory in searched {
            directories.insert(directory.to_owned(), found.clone());
        }
        Ok(found)
    }

    pub(crate) fn read(&self, path: &Path) -> io::Result<Arc<str>> {
        if let Some(source) = locked(&self.sources).get(path) {
            return Ok(Arc::clone(source));
        }
        let source: Arc<str> = fs::read_to_string(path)?.into();
        locked(&self.sources).insert(path.to_owned(), Arc::clone(&source));
        Ok(source)
    }

    pub(crate) fn tailwind(&self, path: &Path) -> io::Result<Option<tailwind::Config>> {
        let Some(config_path) = self.nearest(path, TAILWIND_CONFIGS)? else {
            return Ok(None);
        };
        if let Some(config) = locked(&self.tailwind).get(&config_path) {
            return Ok(config.clone());
        }
        let config = match tailwind::Config::from_path(&config_path) {
            // Automatically discovered configs can contain executable JavaScript.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
            result => Some(result?),
        };
        locked(&self.tailwind).insert(config_path, config.clone());
        Ok(config)
    }
}

fn first_existing(directory: &Path, filenames: &[&str]) -> io::Result<Option<PathBuf>> {
    for filename in filenames {
        let config = directory.join(filename);
        if config.try_exists()? {
            return Ok(Some(config));
        }
    }
    Ok(None)
}
