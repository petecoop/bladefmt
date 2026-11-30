mod paths;
mod self_update;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use bladefmt::{ConfigCache, FormatResult, Formatter, SkipReason};
use rayon::prelude::*;

const THREADS_ENV: &str = "BLADEFMT_THREADS";
// Matches the stack size Mago uses.
const WORKER_STACK_BYTES: usize = 12 * 1024 * 1024;

const HELP: &str = "\
Usage: bladefmt [--check | --write] [--config PATH] [--threads N] [PATH]...
       bladefmt [--config PATH] --stdin-filepath FILE.blade.php
       bladefmt self-update [VERSION]
       bladefmt version | -v | --version

PATH accepts files, directories, and quoted globs. Prefix an exclusion with
'!', for example '!**/fixtures/*.blade.php'. With no positive paths, search
the current directory recursively for .blade.php files.

Write changes in place by default. Use --check to list files that would change
and exit 1, or --stdin-filepath to format a buffer to stdout. Use
--no-error-on-unmatched-pattern to allow an empty file selection.

Format files in parallel on one thread per CPU. Use --threads N or the
BLADEFMT_THREADS environment variable to set the thread count; the flag takes
precedence and 0 means one per CPU. A single file or stdin is formatted on the
current thread.

Use self-update to install the latest release, or VERSION, when bladefmt was
installed with the standalone installer.";

#[derive(Clone, Copy)]
enum Mode {
    Write,
    Check,
}

struct Options {
    mode: Mode,
    targets: Vec<PathBuf>,
    stdin_path: Option<PathBuf>,
    config: Option<PathBuf>,
    allow_empty: bool,
    threads: Option<NonZeroUsize>,
}

enum Command {
    Format(Options),
    Help,
    SelfUpdate(Option<String>),
    Version,
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.peekable();
    if args.peek().is_some_and(|arg| arg == "self-update") {
        args.next();
        let version = args.next().map(|arg| arg.to_string_lossy().into_owned());
        if let Some(extra) = args.next() {
            return Err(format!("unexpected argument {}", extra.to_string_lossy()));
        }
        return Ok(Command::SelfUpdate(version));
    }
    let mut mode = None;
    let mut targets = Vec::new();
    let mut stdin_path = None;
    let mut config = None;
    let mut allow_empty = false;
    let mut threads = None;

    while let Some(arg) = args.next() {
        let value = |args: &mut dyn Iterator<Item = OsString>| {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("missing value for {}", arg.to_string_lossy()))
        };
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Command::Help),
            Some("version" | "-v" | "--version") => return Ok(Command::Version),
            Some("--check" | "--write") if mode.is_none() => {
                mode = Some(if arg == "--check" {
                    Mode::Check
                } else {
                    Mode::Write
                });
            }
            Some("--check" | "--write") => return Err("choose either --check or --write".into()),
            Some("-c" | "--config") => config = Some(value(&mut args)?),
            Some("--stdin-filepath") if stdin_path.is_none() => {
                stdin_path = Some(value(&mut args)?)
            }
            Some("--no-error-on-unmatched-pattern") => allow_empty = true,
            Some("--threads") => {
                let count = args.next().ok_or("missing value for --threads")?;
                threads = Some(parse_thread_count("--threads", &count.to_string_lossy())?);
            }
            Some(flag) if flag.starts_with("--threads=") => {
                threads = Some(parse_thread_count(
                    "--threads",
                    &flag["--threads=".len()..],
                )?);
            }
            Some("--") => {
                targets.extend(args.map(PathBuf::from));
                break;
            }
            Some(flag) if flag.starts_with("--config=") => {
                config = Some(PathBuf::from(&flag["--config=".len()..]));
            }
            Some(flag) if flag.starts_with("--stdin-filepath=") && stdin_path.is_none() => {
                stdin_path = Some(PathBuf::from(&flag["--stdin-filepath=".len()..]));
            }
            _ if arg.to_string_lossy().starts_with('-') => {
                return Err(format!("unexpected argument {}", arg.to_string_lossy()));
            }
            _ => targets.push(arg.into()),
        }
    }

    if let Some(path) = &stdin_path {
        if !targets.is_empty() || mode.is_some() || allow_empty {
            return Err(
                "--stdin-filepath cannot be combined with file targets or file modes".into(),
            );
        }
        if !paths::is_blade(path) {
            return Err("--stdin-filepath expects a .blade.php path".into());
        }
    }
    Ok(Command::Format(Options {
        mode: mode.unwrap_or(Mode::Write),
        targets,
        stdin_path,
        config,
        allow_empty,
        threads: configured_threads(threads)?,
    }))
}

fn parse_thread_count(source: &str, value: &str) -> Result<usize, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("{source} expects a non-negative integer, got {value:?}"))
}

fn configured_threads(flag: Option<usize>) -> Result<Option<NonZeroUsize>, String> {
    let requested = match flag {
        Some(count) => Some(count),
        None => match env::var(THREADS_ENV) {
            Ok(value) if !value.trim().is_empty() => Some(parse_thread_count(THREADS_ENV, &value)?),
            _ => None,
        },
    };
    Ok(requested.and_then(NonZeroUsize::new))
}

fn worker_count(configured: Option<NonZeroUsize>, file_count: usize) -> usize {
    let requested = configured
        .or_else(|| std::thread::available_parallelism().ok())
        .map_or(1, NonZeroUsize::get);
    requested.min(file_count).max(1)
}

fn format_source(
    source: &str,
    path: &Path,
    config: Option<&Path>,
    cache: &ConfigCache,
) -> io::Result<FormatResult> {
    Formatter::from_path_cached(path, config, cache)?.format_with_outcome(source)
}

fn report_skip(path: &Path, reason: &SkipReason) {
    eprintln!("{} skipped ({reason})", path.display());
}

enum FileOutcome {
    Unchanged,
    Changed,
    Skipped(SkipReason),
}

fn run(options: Options) -> io::Result<ExitCode> {
    let started = Instant::now();
    let config = options.config.as_deref();
    if let Some(path) = options.stdin_path {
        let mut source = String::new();
        io::stdin().read_to_string(&mut source)?;
        let output = match format_source(&source, &path, config, &ConfigCache::default())? {
            FormatResult::Formatted(output) => output,
            FormatResult::Skipped(reason) => {
                report_skip(&path, &reason);
                source
            }
        };
        io::stdout().lock().write_all(output.as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }

    let cwd = env::current_dir()?;
    let files: Vec<PathBuf> = paths::discover(&cwd, &options.targets)?
        .into_iter()
        .collect();
    if files.is_empty() && !options.allow_empty {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No .blade.php files matched the given paths.",
        ));
    }

    let file_count = files.len();
    let workers = worker_count(options.threads, file_count);
    let outcomes = format_files(&files, config, options.mode, workers)?;
    let mut changed = false;
    let mut failed = false;
    for (path, outcome) in files.iter().zip(outcomes) {
        let display_path = path
            .strip_prefix(&cwd)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        match outcome {
            Ok(FileOutcome::Changed) if matches!(options.mode, Mode::Check) => {
                println!("{display_path}");
                changed = true;
            }
            Ok(FileOutcome::Skipped(reason)) => report_skip(path, &reason),
            Ok(_) => {}
            Err(error) => {
                eprintln!("{display_path}: {error}");
                failed = true;
            }
        }
    }
    eprintln!(
        "Finished in {}ms on {file_count} {} using {workers} {}.",
        started.elapsed().as_millis(),
        if file_count == 1 { "file" } else { "files" },
        if workers == 1 { "thread" } else { "threads" },
    );
    Ok(ExitCode::from(if failed {
        2
    } else if changed {
        1
    } else {
        0
    }))
}

fn format_files(
    files: &[PathBuf],
    config: Option<&Path>,
    mode: Mode,
    workers: usize,
) -> io::Result<Vec<io::Result<FileOutcome>>> {
    let cache = ConfigCache::default();
    let format = |path: &PathBuf| format_file(path, config, &cache, mode);
    if workers == 1 {
        return Ok(files.iter().map(format).collect());
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .stack_size(WORKER_STACK_BYTES)
        .build()
        .map_err(io::Error::other)?;
    Ok(pool.install(|| files.par_iter().map(format).collect()))
}

fn format_file(
    path: &Path,
    config: Option<&Path>,
    cache: &ConfigCache,
    mode: Mode,
) -> io::Result<FileOutcome> {
    let source = fs::read_to_string(path)?;
    let output = match format_source(&source, path, config, cache)? {
        FormatResult::Formatted(output) => output,
        FormatResult::Skipped(reason) => return Ok(FileOutcome::Skipped(reason)),
    };
    if source == output {
        return Ok(FileOutcome::Unchanged);
    }
    if matches!(mode, Mode::Write) {
        fs::write(path, output)?;
    }
    Ok(FileOutcome::Changed)
}

fn main() -> ExitCode {
    // The main thread stack size varies by platform, so run on one we size ourselves.
    std::thread::Builder::new()
        .stack_size(WORKER_STACK_BYTES)
        .spawn(run_cli)
        .expect("spawn main thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn run_cli() -> ExitCode {
    let result = match parse_args(env::args_os().skip(1)) {
        Ok(Command::Format(options)) => run(options).map_err(|error| error.to_string()),
        Ok(Command::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("bladefmt {}", env!("BLADEFMT_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::SelfUpdate(version)) => self_update::run(version),
        Err(error) => Err(format!("{error}\n\n{HELP}")),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
