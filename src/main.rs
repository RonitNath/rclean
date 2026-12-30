mod action;
mod discover;
mod execute;
mod format;
mod path_lock;
mod proc;
mod remove;
mod ui;

use action::{ActionReport, ActionState, Progress};
use format::{human_duration, human_size};
use path_lock::PathLocks;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::Instant;
use threadpool::ThreadPool;

const EXIT_FAILURE: i32 = 1;
const EXIT_CANCELLED: i32 = 130;

fn main() {
    let run_started = Instant::now();
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if options.help {
        println!("{USAGE}");
        return;
    }
    let root = match options.root.clone().map_or_else(cleanup_root, |path| {
        fs::canonicalize(&path).map_err(|error| format!("Could not open {}: {error}", path.display()))
    }) {
        Ok(root) => Arc::new(root),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(EXIT_FAILURE);
        }
    };

    eprintln!("Scanning {}", format::display_path(&root));
    let (mut actions, discovery_errors) = discover::discover_actions(&root);
    // User caches live outside ROOT, so each action is checked against the tree it belongs to.
    let home = std::env::var_os("HOME").map(PathBuf::from).and_then(|home| fs::canonicalize(home).ok());
    if options.caches {
        match &home {
            Some(home) => actions.extend(discover::user_cache_actions(home)),
            None => eprintln!("--caches: no home directory; skipped"),
        }
    }
    let home = Arc::new(home.unwrap_or_else(|| (*root).clone()));
    actions.retain(|action| !is_skipped(&action.path, &options.skip));
    if options.dry_run {
        dry_run(&actions, &discovery_errors);
        return;
    }

    let progress: Vec<Arc<Progress>> = actions
        .iter()
        .map(|_| Arc::new(Progress::default()))
        .collect();
    let cancel = Arc::new(AtomicBool::new(false));
    let locks = Arc::new(PathLocks::default());
    let (sender, receiver) = mpsc::channel();

    let pool = ThreadPool::new(worker_count());
    for (index, action) in actions.iter().enumerate() {
        let action = action.clone();
        let sender = sender.clone();
        let root = Arc::clone(if action.path.starts_with(root.as_path()) { &root } else { &home });
        let locks = Arc::clone(&locks);
        let cancel = Arc::clone(&cancel);
        let progress = Arc::clone(&progress[index]);
        pool.execute(move || {
            let report = execute::execute_action(&action, &root, &locks, &progress, &cancel);
            progress.set_state(ActionState::Done);
            let _ = sender.send((index, report));
        });
    }
    // The UI loop ends when the last report lands, so no stray sender may live
    // past this point.
    drop(sender);

    let outcome = ui::run(&ui::RunContext {
        root: &root,
        actions: &actions,
        progress: &progress,
        receiver: &receiver,
        discovery_errors: &discovery_errors,
        cancel: &cancel,
        started: run_started,
    });

    pool.join();

    let mut reports = outcome.reports;
    while let Ok(pair) = receiver.try_recv() {
        reports.push(pair);
    }
    reports.sort_by_key(|(index, _)| *index);
    let reports: Vec<ActionReport> = reports.into_iter().map(|(_, report)| report).collect();

    // The dashboard painted over the scrollback, so the durable record of what
    // happened is printed only after the terminal is restored.
    if !outcome.already_logged {
        for error in &discovery_errors {
            eprintln!("[discovery error] {error}");
        }
        for report in &reports {
            ui::print_report(report);
        }
    }

    let failures = report_summary(
        &reports,
        actions.len(),
        discovery_errors.len(),
        run_started,
    );

    if outcome.cancelled {
        std::process::exit(EXIT_CANCELLED);
    }
    if failures > 0 {
        std::process::exit(EXIT_FAILURE);
    }
}

const USAGE: &str = "rclean [--dry-run] [--caches] [--skip DIR]... [ROOT]

Removes regenerable output under ROOT (default: the parent of the current directory): node_modules,
Python environments, Next.js, Nx, Zig and Python caches, CMake build trees, Playwright results,
scratch directories, and cargo targets (skipped while a build holds the target).

  -n, --dry-run   list what would be removed, with sizes, and remove nothing
      --caches    also clear per-user browser and package caches (Chrome, Firefox, pnpm, yarn, uv,
                  pip, bun, npm, cargo registry and git, Go modules, nix, cargo-xwin); their tools
                  refill them on demand
      --skip DIR  leave everything under DIR alone, and any project whose output DIR is
                  (--skip proj/target keeps proj's cargo target); repeatable
  -h, --help      this text";

#[derive(Default)]
struct Options {
    dry_run: bool,
    caches: bool,
    help: bool,
    root: Option<PathBuf>,
    skip: Vec<PathBuf>,
}

impl Options {
    /// An argument that is not understood stops the run: a mistyped flag must never start a clean.
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-n" | "--dry-run" => options.dry_run = true,
                "--caches" => options.caches = true,
                "-h" | "--help" => options.help = true,
                "--skip" => {
                    let dir = args.next().ok_or("--skip needs a directory")?;
                    let dir = fs::canonicalize(&dir).map_err(|error| format!("--skip {dir}: {error}"))?;
                    options.skip.push(dir);
                }
                flag if flag.starts_with('-') => return Err(format!("rclean does not know {flag}")),
                _ if options.root.is_some() => return Err("rclean takes one ROOT".to_string()),
                path => options.root = Some(PathBuf::from(path)),
            }
        }
        Ok(options)
    }
}

/// A skip covers an action that sits inside it, and also one it sits inside: `--skip proj/target`
/// must hold back the cargo action on `proj`, which is the thing that would remove `proj/target`.
fn is_skipped(action: &std::path::Path, skips: &[PathBuf]) -> bool {
    skips.iter().any(|skip| action.starts_with(skip) || skip.starts_with(action))
}

fn dry_run(actions: &[action::Action], discovery_errors: &[String]) {
    let cancel = AtomicBool::new(false);
    let mut rows: Vec<(u64, &action::Action)> = actions
        .iter()
        .map(|action| {
            let path = if action.kind == action::ActionKind::Cargo { action.path.join("target") } else { action.path.clone() };
            (if path.is_dir() { remove::measure_tree(&path, &cancel) } else { 0 }, action)
        })
        .filter(|(bytes, _)| *bytes > 0)
        .collect();
    rows.sort_by(|left, right| right.0.cmp(&left.0));
    for (bytes, action) in &rows {
        println!("{:>10}  {:<12} {}", human_size(*bytes), action.kind.label(), format::display_path(&action.path));
    }
    for error in discovery_errors {
        eprintln!("[discovery error] {error}");
    }
    let total: u64 = rows.iter().map(|(bytes, _)| *bytes).sum();
    println!("Dry run: {} in {} of {} places; nothing removed", human_size(total), rows.len(), actions.len());
}

fn report_summary(
    reports: &[ActionReport],
    action_count: usize,
    discovery_error_count: usize,
    run_started: Instant,
) -> u64 {
    let reclaimed_bytes: u64 = reports.iter().map(|report| report.reclaimed_bytes).sum();
    let files_removed: u64 = reports.iter().map(|report| report.files_removed).sum();
    let productive = reports
        .iter()
        .filter(|report| report.reclaimed_bytes > 0)
        .count();
    let skipped = reports.iter().filter(|report| report.skipped).count();
    let failures = reports
        .iter()
        .map(|report| report.error_count)
        .sum::<u64>()
        + discovery_error_count as u64
        + action_count.saturating_sub(reports.len()) as u64;

    let mut line = format!(
        "Complete: {productive} of {} actions reclaimed space, {} across {}, {}, {} total",
        reports.len(),
        human_size(reclaimed_bytes),
        plural(files_removed, "file"),
        plural(failures, "problem"),
        human_duration(run_started.elapsed())
    );
    if skipped > 0 {
        line.push_str(&format!(" ({skipped} skipped: build running)"));
    }
    println!("{line}");

    failures
}

fn plural(count: u64, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn cleanup_root() -> Result<PathBuf, String> {
    let current = std::env::current_dir()
        .map_err(|error| format!("Could not get current directory: {error}"))?;
    let parent = current
        .parent()
        .ok_or_else(|| "Current directory has no parent".to_string())?;
    fs::canonicalize(parent).map_err(|error| {
        format!(
            "Could not canonicalize cleanup root {}: {error}",
            parent.display()
        )
    })
}

fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
}

#[cfg(test)]
mod tests {
    use super::{is_skipped, Options};
    use std::path::{Path, PathBuf};

    #[test]
    fn a_skip_inside_an_action_holds_the_action_back() {
        let skips = [PathBuf::from("/dev/proj/target")];
        assert!(is_skipped(Path::new("/dev/proj"), &skips), "the cargo action on proj removes proj/target");
        assert!(is_skipped(Path::new("/dev/proj/target/debug"), &skips));
        assert!(!is_skipped(Path::new("/dev/proj/node_modules"), &skips));
        assert!(!is_skipped(Path::new("/dev/proj-w-1"), &skips));
    }

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn an_unknown_flag_never_starts_a_clean() {
        assert!(parse(&["--version"]).is_err());
        assert!(parse(&["--dryrun"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
        assert!(parse(&["--help"]).unwrap().help);
        let options = parse(&["-n", "/tmp"]).unwrap();
        assert!(options.dry_run && options.root.is_some());
    }
}
