use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use ec4rs::{ConfigFile, Properties, PropertiesSource, Section};
use rustc_hash::FxHashMap;

use crate::engine::{MagoConfig, ParsedOxfmtConfig};
use crate::tailwind;

pub(crate) const EDITORCONFIGS: &[&str] = &[".editorconfig"];
pub(crate) const OXFMT_CONFIGS: &[&str] = &[".oxfmtrc.json", ".oxfmtrc.jsonc"];
pub(crate) const MAGO_CONFIGS: &[&str] = &["mago.toml"];
pub(crate) const TAILWIND_CONFIGS: &[&str] = &[
    "tailwind.config.js",
    "tailwind.config.cjs",
    "tailwind.config.mjs",
    "tailwind.config.json",
];

pub(crate) static DEFAULT_TAILWIND_SORTER: LazyLock<Arc<tailwind::Sorter>> =
    LazyLock::new(|| Arc::new(tailwind::Sorter::new(None)));

pub(crate) struct ParsedEditorConfig {
    is_root: bool,
    sections: Vec<Section>,
}

pub(crate) struct DirectoryConfigs {
    pub(crate) has_editorconfig: bool,
    pub(crate) oxfmt: Option<PathBuf>,
    pub(crate) mago: Option<PathBuf>,
    pub(crate) tailwind: Arc<tailwind::Sorter>,
}

/// Shares configuration file lookups between formatters.
///
/// Use one cache for a single formatting run over many templates. Files that
/// change after they were first read are not reloaded.
#[derive(Default)]
pub struct ConfigCache {
    nearest: RwLock<FxHashMap<&'static str, FxHashMap<PathBuf, Option<PathBuf>>>>,
    directories: RwLock<FxHashMap<PathBuf, Arc<DirectoryConfigs>>>,
    sources: RwLock<FxHashMap<PathBuf, Arc<str>>>,
    tailwind: RwLock<FxHashMap<PathBuf, Arc<tailwind::Sorter>>>,
    editorconfig: RwLock<FxHashMap<PathBuf, Arc<ParsedEditorConfig>>>,
    mago: RwLock<FxHashMap<PathBuf, Arc<MagoConfig>>>,
    oxfmt: RwLock<FxHashMap<PathBuf, Arc<ParsedOxfmtConfig>>>,
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

impl ConfigCache {
    pub(crate) fn directory_configs(&self, path: &Path) -> io::Result<Arc<DirectoryConfigs>> {
        if let Some(parent) = path.parent()
            && let Some(cached) = read_lock(&self.directories).get(parent)
        {
            return Ok(Arc::clone(cached));
        }
        let has_editorconfig = self.nearest(path, EDITORCONFIGS)?.is_some();
        let oxfmt = self.nearest(path, OXFMT_CONFIGS)?;
        let mago = self.nearest(path, MAGO_CONFIGS)?;
        let tailwind = self.tailwind_sorter(path)?;
        let resolved = Arc::new(DirectoryConfigs {
            has_editorconfig,
            oxfmt,
            mago,
            tailwind,
        });
        if let Some(parent) = path.parent() {
            write_lock(&self.directories).insert(parent.to_owned(), Arc::clone(&resolved));
        }
        Ok(resolved)
    }

    /// Find the closest ancestor directory of `path` that holds one of `filenames`.
    pub(crate) fn nearest(
        &self,
        path: &Path,
        filenames: &'static [&'static str],
    ) -> io::Result<Option<PathBuf>> {
        let key = filenames[0];
        if let Some(parent) = path.parent()
            && let Some(cached) = read_lock(&self.nearest)
                .get(key)
                .and_then(|directories| directories.get(parent))
        {
            return Ok(cached.clone());
        }
        let mut searched = Vec::new();
        let mut found = None;
        for directory in path.ancestors().skip(1) {
            if let Some(cached) = read_lock(&self.nearest)
                .get(key)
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
        if !searched.is_empty() {
            let mut nearest = write_lock(&self.nearest);
            let directories = nearest.entry(key).or_default();
            for directory in searched {
                directories.insert(directory.to_owned(), found.clone());
            }
        }
        Ok(found)
    }

    pub(crate) fn read(&self, path: &Path) -> io::Result<Arc<str>> {
        if let Some(source) = read_lock(&self.sources).get(path) {
            return Ok(Arc::clone(source));
        }
        let source: Arc<str> = fs::read_to_string(path)?.into();
        write_lock(&self.sources).insert(path.to_owned(), Arc::clone(&source));
        Ok(source)
    }

    pub(crate) fn tailwind_sorter(&self, path: &Path) -> io::Result<Arc<tailwind::Sorter>> {
        let Some(config_path) = self.nearest(path, TAILWIND_CONFIGS)? else {
            return Ok(Arc::clone(&DEFAULT_TAILWIND_SORTER));
        };
        if let Some(sorter) = read_lock(&self.tailwind).get(&config_path) {
            return Ok(Arc::clone(sorter));
        }
        let config = match tailwind::Config::from_path(&config_path) {
            // Automatically discovered configs can contain executable JavaScript.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
            result => Some(result?),
        };
        let sorter = match config {
            Some(config) => Arc::new(tailwind::Sorter::new(Some(config))),
            None => Arc::clone(&DEFAULT_TAILWIND_SORTER),
        };
        write_lock(&self.tailwind).insert(config_path, Arc::clone(&sorter));
        Ok(sorter)
    }

    pub(crate) fn editorconfig_properties(&self, path: &Path) -> io::Result<Option<Properties>> {
        let Some(first) = self.nearest(path, EDITORCONFIGS)? else {
            return Ok(None);
        };
        let mut chain = Vec::new();
        let mut current = Some(first);
        while let Some(config_path) = current {
            let parsed = self.parse_editorconfig(&config_path)?;
            let is_root = parsed.is_root;
            let parent_dir = config_path.parent().map(Path::to_path_buf);
            chain.push((config_path, parsed));
            if is_root {
                break;
            }
            current = match parent_dir {
                Some(dir) => self.nearest(&dir, EDITORCONFIGS)?,
                None => None,
            };
        }
        let mut properties = Properties::new();
        for (config_path, parsed) in chain.iter().rev() {
            let relative = config_path
                .parent()
                .and_then(|parent| path.strip_prefix(parent).ok())
                .unwrap_or(path);
            for section in &parsed.sections {
                let _ = section.apply_to(&mut properties, relative);
            }
        }
        Ok(Some(properties))
    }

    fn parse_editorconfig(&self, config_path: &Path) -> io::Result<Arc<ParsedEditorConfig>> {
        if let Some(parsed) = read_lock(&self.editorconfig).get(config_path) {
            return Ok(Arc::clone(parsed));
        }
        let mut file = ConfigFile::open(config_path).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(".editorconfig: {error}"),
            )
        })?;
        let is_root = file.reader.is_root;
        let mut sections = Vec::new();
        while let Some(section) = file.next() {
            let section = section.map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(".editorconfig: {}", file.add_error_context(error)),
                )
            })?;
            sections.push(section);
        }
        let parsed = Arc::new(ParsedEditorConfig { is_root, sections });
        write_lock(&self.editorconfig).insert(config_path.to_owned(), Arc::clone(&parsed));
        Ok(parsed)
    }

    pub(crate) fn mago_config(
        &self,
        path: &Path,
        parse: impl FnOnce(&str) -> io::Result<MagoConfig>,
    ) -> io::Result<Arc<MagoConfig>> {
        if let Some(config) = read_lock(&self.mago).get(path) {
            return Ok(Arc::clone(config));
        }
        let source = self.read(path)?;
        let config = parse(source.trim_start_matches('\u{feff}'))
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
        let config = Arc::new(config);
        write_lock(&self.mago).insert(path.to_owned(), Arc::clone(&config));
        Ok(config)
    }

    pub(crate) fn oxfmt_config(
        &self,
        path: &Path,
        parse: impl FnOnce(&str) -> io::Result<ParsedOxfmtConfig>,
    ) -> io::Result<Arc<ParsedOxfmtConfig>> {
        if let Some(config) = read_lock(&self.oxfmt).get(path) {
            return Ok(Arc::clone(config));
        }
        let source = self.read(path)?;
        let config = parse(source.trim_start_matches('\u{feff}'))
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
        let config = Arc::new(config);
        write_lock(&self.oxfmt).insert(path.to_owned(), Arc::clone(&config));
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
