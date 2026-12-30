use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use oxc_config::{
    GitignoreChecker, GlobSet, all_paths_have_vcs_boundary, configure_walk_builder,
    validate_glob_pattern,
};
use rustc_hash::FxHashSet;

pub fn is_blade(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(b".blade.php"))
}

pub fn discover(cwd: &Path, targets: &[PathBuf]) -> io::Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    discover_with(cwd, targets, |path| {
        files.insert(path);
    })?;
    Ok(files)
}

pub fn discover_with(
    cwd: &Path,
    targets: &[PathBuf],
    mut on_file: impl FnMut(PathBuf),
) -> io::Result<()> {
    let mut explicit = BTreeSet::new();
    let mut patterns = Vec::new();
    let mut excludes = GitignoreBuilder::new(cwd);
    for target in targets {
        if let Some(pattern) = target.to_str().and_then(|text| text.strip_prefix('!')) {
            if pattern.is_empty() {
                return Err(invalid_input("missing pattern after '!'"));
            }
            excludes.add_line(None, pattern).map_err(invalid_input)?;
            continue;
        }

        // An existing path can contain glob characters, e.g. views/[id].blade.php.
        let path: PathBuf = cwd.join(target).components().collect();
        if let Some(pattern) = target.to_str()
            && pattern.contains(['*', '?', '[', '{'])
            && !path.exists()
        {
            let pattern = pattern
                .strip_prefix("./")
                .map_or(pattern, |rest| rest.trim_start_matches('/'));
            validate_glob_pattern(pattern).map_err(invalid_input)?;
            patterns.push(pattern);
        } else {
            explicit.insert(path);
        }
    }

    let excludes = excludes.build().map_err(invalid_input)?;
    let prettier_ignore = cwd.join(".prettierignore");
    let mut ignores = Vec::new();
    if !excludes.is_empty() {
        ignores.push(excludes);
    }
    if prettier_ignore.try_exists()? {
        let (matcher, error) = Gitignore::new(prettier_ignore);
        if let Some(error) = error {
            return Err(invalid_input(error));
        }
        ignores.push(matcher);
    }

    if explicit.is_empty() && patterns.is_empty() {
        explicit.insert(cwd.to_owned());
    }
    let mut seen = FxHashSet::default();
    let mut directories = Vec::new();
    for mut path in explicit {
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(path_error(&path, error)),
        };
        // Resolve parent components before comparing targets to ignore roots or deduplicating.
        if path.components().any(|part| part == Component::ParentDir) {
            path = path
                .canonicalize()
                .map_err(|error| path_error(&path, error))?;
        }
        if ignores
            .iter()
            .any(|matcher| ignored_with_parents(matcher, &path, metadata.is_dir()))
        {
            continue;
        }
        if metadata.is_dir() {
            directories.push(path);
        } else if metadata.is_file() && is_blade(&path) && seen.insert(path.clone()) {
            on_file(path);
        }
    }

    // Walk explicit directories in full. Include patterns select additional files from cwd.
    let globs = GlobSet::new(patterns);
    let mut roots = directories.clone();
    if !globs.is_empty() && !roots.iter().any(|root| cwd.starts_with(root)) {
        roots.push(cwd.to_owned());
    }
    let mut gitignore = GitignoreChecker::new();
    roots.retain(|root| {
        !root.file_name().is_some_and(is_excluded_dir)
            && !ignores
                .iter()
                .any(|matcher| ignored_with_parents(matcher, root, true))
            && !gitignore.is_gitignored_walk_root(root, cwd)
    });
    directories.retain(|directory| roots.contains(directory));

    let Some(first) = roots.first() else {
        return Ok(());
    };
    let mut walk = WalkBuilder::new(first);
    for root in &roots[1..] {
        walk.add(root);
    }
    configure_walk_builder(&mut walk, all_paths_have_vcs_boundary(&roots, cwd), true)
        .follow_links(false)
        .filter_entry(move |entry| {
            let Some(kind) = entry.file_type() else {
                return false;
            };
            if kind.is_dir() {
                if is_excluded_dir(entry.file_name()) {
                    return false;
                }
            } else if !kind.is_file() || !is_blade(entry.path()) {
                return false;
            }
            !ignores
                .iter()
                .any(|matcher| matcher.matched(entry.path(), kind.is_dir()).is_ignore())
        });

    for entry in walk.build() {
        let entry = entry.map_err(io::Error::other)?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let in_directory = directories
            .iter()
            .any(|directory| path.starts_with(directory));
        if (in_directory
            || path.strip_prefix(cwd).is_ok_and(|relative| {
                globs.is_match(&relative.to_string_lossy())
                    || globs.is_match(&path.to_string_lossy())
            }))
            && seen.insert(path.clone())
        {
            on_file(path);
        }
    }
    Ok(())
}

fn ignored_with_parents(matcher: &Gitignore, path: &Path, is_dir: bool) -> bool {
    let root = matcher.path();
    path != root
        && path.starts_with(root)
        && (matcher.matched(path, is_dir).is_ignore()
            || path
                .ancestors()
                .skip(1)
                .take_while(|parent| *parent != root)
                .any(|parent| matcher.matched(parent, true).is_ignore()))
}

fn is_excluded_dir(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(".git" | ".jj" | ".sl" | ".svn" | ".hg" | "node_modules")
    )
}

fn invalid_input(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
