mod boost;
mod paths;
mod self_update;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Instant;

use bladefmt::{ConfigCache, FormatResult, Formatter, SkipReason};

const THREADS_ENV: &str = "BLADEFMT_THREADS";
// Matches the stack size Mago uses.
const WORKER_STACK_BYTES: usize = 12 * 1024 * 1024;

const HELP: &str = "\
Usage: bladefmt [--check | --write] [--config PATH] [--threads N] [PATH]...
       bladefmt [--config PATH] --stdin-filepath FILE.blade.php
       bladefmt --self-update [VERSION]
       bladefmt --boost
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

Run 'bladefmt --self-update -h' or 'bladefmt --boost -h' for help on those
commands.";

const SELF_UPDATE_HELP: &str = "\
Usage: bladefmt --self-update [VERSION]

Install the latest bladefmt release, or VERSION, in place of this copy. Only
works when bladefmt was installed with the standalone installer script; update
other copies with the tool that installed them. Set BLADEFMT_GITHUB_TOKEN to avoid
GitHub API rate limits.";

const BOOST_HELP: &str = "\
Usage: bladefmt --boost

Write .ai/guidelines/bladefmt.md with instructions for AI agents on formatting
Blade files with bladefmt. Run from the root of a Laravel project whose
composer.json requires laravel/boost, then run 'php artisan boost:update' to
add the guideline to your agent files. Running it again replaces the file with
the guideline for this version of bladefmt.";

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
    Help(&'static str),
    SelfUpdate(Option<String>),
    Boost,
    Version,
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.peekable();
    match args.peek().and_then(|arg| arg.to_str()) {
        Some("--self-update") => {
            args.next();
            return Ok(match subcommand_values(args, 1, SELF_UPDATE_HELP)? {
                None => Command::Help(SELF_UPDATE_HELP),
                Some(mut values) => Command::SelfUpdate(values.pop()),
            });
        }
        Some("--boost") => {
            args.next();
            return Ok(match subcommand_values(args, 0, BOOST_HELP)? {
                None => Command::Help(BOOST_HELP),
                Some(_) => Command::Boost,
            });
        }
        _ => {}
    }
    parse_format_args(args).map_err(|error| format!("{error}\n\n{HELP}"))
}

fn parse_format_args(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.peekable();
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
            Some("-h" | "--help") => return Ok(Command::Help(HELP)),
            Some("version" | "-v" | "--version") => return Ok(Command::Version),
            Some(command @ ("--self-update" | "--boost")) => {
                return Err(format!("{command} must be the first argument"));
            }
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

/// Returns None when help is requested, otherwise up to `max` positional values.
fn subcommand_values(
    args: impl Iterator<Item = OsString>,
    max: usize,
    help: &str,
) -> Result<Option<Vec<String>>, String> {
    let values: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    if values
        .iter()
        .any(|value| value == "-h" || value == "--help")
    {
        return Ok(None);
    }
    if let Some(extra) = values.get(max) {
        return Err(format!("unexpected argument {extra}\n\n{help}"));
    }
    Ok(Some(values))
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
    let requested_threads = options
        .threads
        .or_else(|| std::thread::available_parallelism().ok())
        .map_or(1, NonZeroUsize::get);
    let single_explicit_file = options.targets.len() == 1
        && !options.targets[0]
            .to_str()
            .is_some_and(|t| t.starts_with('!') || t.contains(['*', '?', '[', '{']))
        && cwd.join(&options.targets[0]).is_file();

    let mut outcomes = if requested_threads == 1 || single_explicit_file {
        let files = paths::discover(&cwd, &options.targets)?;
        let cache = ConfigCache::default();
        files
            .into_iter()
            .map(|path| {
                let outcome = format_file(&path, config, &cache, options.mode);
                (path, outcome)
            })
            .collect::<Vec<_>>()
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(requested_threads)
            .stack_size(WORKER_STACK_BYTES)
            .build()
            .map_err(io::Error::other)?;
        let cache = ConfigCache::default();
        let results = Mutex::new(Vec::new());
        let mode = options.mode;
        let discover_result = pool.scope(|scope| {
            paths::discover_with(&cwd, &options.targets, |path| {
                let cache = &cache;
                let results = &results;
                scope.spawn(move |_| {
                    let outcome = format_file(&path, config, cache, mode);
                    results.lock().unwrap().push((path, outcome));
                });
            })
        });
        discover_result?;
        let mut results = results.into_inner().unwrap();
        results.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        results
    };

    if outcomes.is_empty() && !options.allow_empty {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No .blade.php files matched the given paths.",
        ));
    }

    let file_count = outcomes.len();
    let workers = worker_count(options.threads, file_count);
    let mut changed = false;
    let mut failed = false;
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for (path, outcome) in outcomes.drain(..) {
        let display_path = path
            .strip_prefix(&cwd)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        match outcome {
            Ok(FileOutcome::Changed) if matches!(options.mode, Mode::Check) => {
                writeln!(stdout, "{display_path}")?;
                changed = true;
            }
            Ok(FileOutcome::Skipped(reason)) => report_skip(&path, &reason),
            Ok(_) => {}
            Err(error) => {
                eprintln!("{display_path}: {error}");
                failed = true;
            }
        }
    }
    stdout.flush()?;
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
        Ok(Command::Help(help)) => {
            println!("{help}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("bladefmt {}", env!("BLADEFMT_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::SelfUpdate(version)) => self_update::run(version),
        Ok(Command::Boost) => env::current_dir()
            .map_err(|error| error.to_string())
            .and_then(|cwd| boost::run(&cwd)),
        Err(error) => Err(error),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
