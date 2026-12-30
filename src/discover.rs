use crate::action::{Action, ActionKind};
use crate::format::display_path;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn direct_action_kind(name: &str) -> Option<ActionKind> {
    match name {
        "debug" => Some(ActionKind::Debug),
        "node_modules" => Some(ActionKind::NodeModules),
        ".venv" => Some(ActionKind::PythonVenv),
        "scratch" | ".scratch" => Some(ActionKind::Scratch),
        ".next" | ".turbo" | ".zig-cache" | "zig-out" | "__pycache__" | ".pytest_cache" | ".mypy_cache"
        | ".ruff_cache" | ".parcel-cache" | ".svelte-kit" | ".vite" => Some(ActionKind::Cache),
        _ => None,
    }
}

/// Output that tools write under names of the project's choosing, told apart by what is inside:
/// a second Next.js build directory (`.next-billing`), a Python environment (`.venv-music`, `venv`),
/// a cargo target directory under another name (`target-integration`).
fn marked_action_kind(name: &str, directory: &Path, parent: &str) -> Option<ActionKind> {
    // Nx keeps its task cache and project graph in `.nx/cache` and `.nx/workspace-data`; the rest of
    // `.nx` can hold the committed `nxw.js` wrapper, so only those two go.
    if parent == ".nx" && (name == "cache" || name == "workspace-data") {
        return Some(ActionKind::Cache);
    }
    // A CMake build tree: `build*` or `cmake-build-*` holding CMakeCache.txt. One that also holds
    // CMakeLists.txt is an in-source build, where the cache sits beside the source.
    if (name.starts_with("build") || name.starts_with("cmake-build-"))
        && directory.join("CMakeCache.txt").is_file()
        && directory.join("CMakeFiles").is_dir()
        && !directory.join("CMakeLists.txt").exists()
    {
        return Some(ActionKind::Cache);
    }
    // Playwright writes `.last-run.json` into its output directory on every run.
    if name == "test-results" && directory.join(".last-run.json").is_file() {
        return Some(ActionKind::Cache);
    }
    if name.starts_with(".next-") && (directory.join("BUILD_ID").is_file() || directory.join("cache").is_dir() || directory.join("server").is_dir()) {
        return Some(ActionKind::Cache);
    }
    if (name == "venv" || name.starts_with(".venv-")) && directory.join("pyvenv.cfg").is_file() {
        return Some(ActionKind::PythonVenv);
    }
    if name != "target" && directory.join(".rustc_info.json").is_file() && directory.join("CACHEDIR.TAG").is_file() {
        return Some(ActionKind::Cache);
    }
    // `target-integration`, `target-wasm`: a cargo target under a `target` prefix, known by the
    // fingerprint store of a profile directly inside it or inside a target triple.
    if name.starts_with("target") && name != "target" && holds_fingerprints(directory, 2) {
        return Some(ActionKind::Cache);
    }
    None
}

/// A `Cargo.toml` that declares a package or a workspace. A stray or empty one is not a project, and
/// must not make every project below it look like a member that some outer target already covers.
fn has_cargo_manifest(directory: &Path) -> bool {
    fs::read_to_string(directory.join("Cargo.toml")).is_ok_and(|manifest| {
        manifest.lines().map(str::trim_start).any(|line| line.starts_with("[package]") || line.starts_with("[workspace"))
    })
}

fn holds_fingerprints(directory: &Path, depth: u8) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        entry.file_type().is_ok_and(|kind| kind.is_dir())
            && (path.join(".fingerprint").is_dir() || (depth > 1 && holds_fingerprints(&path, depth - 1)))
    })
}

/// Per-user stores that their tools refill on demand: browser caches and package caches. Paths are
/// relative to the home directory; only the ones that exist become actions.
const USER_CACHES: [&str; 31] = [
    "Library/Caches/Google",
    "Library/Caches/Mozilla",
    "Library/Caches/Firefox",
    "Library/Caches/pnpm",
    "Library/Caches/pip",
    "Library/Caches/Homebrew",
    "Library/Caches/colima",
    "Library/Caches/go-build",
    "Library/pnpm/store",
    ".local/share/pnpm/store",
    ".cache/uv",
    ".cache/pip",
    ".cache/pnpm",
    ".cache/yarn",
    ".cache/node/corepack",
    ".cache/node-gyp",
    ".cache/prisma",
    ".cache/google-chrome",
    ".cache/chromium",
    ".cache/mozilla",
    ".cache/zig",
    ".cache/go-build",
    ".cache/cargo-xwin",
    ".cache/nix",
    "go/pkg/mod",
    ".npm/_cacache",
    ".bun/install/cache",
    ".cargo/registry/cache",
    ".cargo/registry/src",
    ".cargo/git/checkouts",
    ".cargo/git/db",
];

pub fn user_cache_actions(home: &Path) -> Vec<Action> {
    USER_CACHES
        .iter()
        .filter_map(|relative| fs::canonicalize(home.join(relative)).ok())
        .filter(|path| path.is_dir() && path.starts_with(home))
        .map(|path| Action { kind: ActionKind::Cache, path })
        .collect()
}

pub fn discover_actions(root: &Path) -> (Vec<Action>, Vec<String>) {
    let mut actions = HashSet::new();
    let mut visited = HashSet::from([root.to_path_buf()]);
    let mut errors = Vec::new();
    let root_is_cargo = has_cargo_manifest(root);
    if root_is_cargo {
        actions.insert(Action {
            kind: ActionKind::Cargo,
            path: root.to_path_buf(),
        });
    }
    walk(
        root,
        root,
        &mut visited,
        &mut actions,
        &mut errors,
        root_is_cargo,
    );

    let mut actions: Vec<_> = actions.into_iter().collect();
    actions.sort_by(|left, right| left.path.cmp(&right.path));
    (actions, errors)
}

fn walk(
    directory: &Path,
    root: &Path,
    visited: &mut HashSet<PathBuf>,
    actions: &mut HashSet<Action>,
    errors: &mut Vec<String>,
    inside_cargo: bool,
) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            errors.push(format!("cannot read {}: {error}", display_path(directory)));
            return;
        }
    };

    let parent_name = directory.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!(
                    "cannot read an entry in {}: {error}",
                    display_path(directory)
                ));
                continue;
            }
        };

        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                errors.push(format!("cannot inspect {}: {error}", display_path(&path)));
                continue;
            }
        };

        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }

        let canonical = match fs::canonicalize(&path) {
            Ok(canonical) => canonical,
            Err(error) => {
                errors.push(format!(
                    "cannot canonicalize {}: {error}",
                    display_path(&path)
                ));
                continue;
            }
        };

        if canonical == root || !canonical.starts_with(root) {
            errors.push(format!(
                "refusing directory outside cleanup root: {}",
                display_path(&canonical)
            ));
            continue;
        }

        if !visited.insert(canonical.clone()) {
            continue;
        }

        let name = entry.file_name();
        let name = name.to_string_lossy();

        // A bare `debug` is only Cargo output when it carries Cargo's
        // fingerprint store; toolchains and libraries ship source dirs named
        // `debug` (zig lib/std/debug, werkzeug/debug).
        let kind = direct_action_kind(&name)
            .filter(|kind| *kind != ActionKind::Debug || canonical.join(".fingerprint").is_dir())
            .or_else(|| marked_action_kind(&name, &canonical, &parent_name));
        if let Some(kind) = kind {
            actions.insert(Action {
                kind,
                path: canonical,
            });
            continue;
        }

        if name == ".git" || name == ".jj" {
            continue;
        }

        // Avoid walking millions of build artifacts. A target belonging to a
        // manifest is already covered by that project's cargo action, so only
        // an orphaned one — a vendored or copied tree with no manifest above
        // it — needs an action of its own.
        if name == "target" {
            if inside_cargo {
                continue;
            }
            let debug = canonical.join("debug");
            let is_real_directory = fs::symlink_metadata(&debug)
                .map(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
                .unwrap_or(false);
            if is_real_directory {
                match fs::canonicalize(&debug) {
                    Ok(debug) if debug != root && debug.starts_with(root) => {
                        actions.insert(Action {
                            kind: ActionKind::Debug,
                            path: debug,
                        });
                    }
                    Ok(debug) => errors.push(format!(
                        "refusing debug directory outside cleanup root: {}",
                        display_path(&debug)
                    )),
                    Err(error) => errors.push(format!(
                        "cannot canonicalize {}: {error}",
                        display_path(&debug)
                    )),
                }
            }
            continue;
        }

        // Workspace members share the workspace-level target directory, so one
        // action at the outermost manifest covers everything below.
        let has_manifest = has_cargo_manifest(&canonical);
        if has_manifest && !inside_cargo {
            actions.insert(Action {
                kind: ActionKind::Cargo,
                path: canonical.clone(),
            });
        }

        walk(
            &canonical,
            root,
            visited,
            actions,
            errors,
            inside_cargo || has_manifest,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: &[u8] = if path.ends_with("Cargo.toml") { b"[package]\nname = \"x\"\n" } else { b"x" };
        fs::write(path, body).unwrap();
    }

    #[test]
    fn a_stray_cargo_toml_does_not_hide_the_projects_below_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(root.join("Cargo.toml"), b"# notes\n").unwrap();
        touch(&root.join("rs/Cargo.toml"));
        touch(&root.join("rs/target/debug/app"));

        let (actions, _) = discover_actions(&root);

        assert_eq!(kinds_for(&actions, ActionKind::Cargo), vec![root.join("rs")]);
    }

    fn kinds_for(actions: &[Action], kind: ActionKind) -> Vec<PathBuf> {
        let mut paths: Vec<_> = actions
            .iter()
            .filter(|action| action.kind == kind)
            .map(|action| action.path.clone())
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn finds_each_reclaimable_directory_kind() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("web/node_modules/pkg/index.js"));
        touch(&root.join("py/.venv/lib/site.py"));
        fs::create_dir_all(root.join("scratch")).unwrap();
        touch(&root.join("rs/Cargo.toml"));
        touch(&root.join("rs/target/debug/app.exe"));

        let (actions, errors) = discover_actions(&root);

        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(
            kinds_for(&actions, ActionKind::NodeModules),
            vec![root.join("web/node_modules")]
        );
        assert_eq!(
            kinds_for(&actions, ActionKind::PythonVenv),
            vec![root.join("py/.venv")]
        );
        assert_eq!(
            kinds_for(&actions, ActionKind::Scratch),
            vec![root.join("scratch")]
        );
        assert_eq!(kinds_for(&actions, ActionKind::Cargo), vec![root.join("rs")]);
        assert!(
            kinds_for(&actions, ActionKind::Debug).is_empty(),
            "the cargo action already covers this project's target"
        );
    }

    // Without a manifest above it there is no cargo action to clean this, so
    // it needs one of its own.
    #[test]
    fn an_orphaned_target_debug_gets_its_own_action() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("vendored/target/debug/leftover.rlib"));

        let (actions, _) = discover_actions(&root);

        assert_eq!(
            kinds_for(&actions, ActionKind::Debug),
            vec![root.join("vendored/target/debug")]
        );
        assert!(kinds_for(&actions, ActionKind::Cargo).is_empty());
    }

    // Workspace members share the root target dir, so only the outer manifest
    // should become an action.
    #[test]
    fn nested_manifests_collapse_to_the_outermost() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("ws/Cargo.toml"));
        touch(&root.join("ws/crates/inner/Cargo.toml"));

        let (actions, _) = discover_actions(&root);

        assert_eq!(kinds_for(&actions, ActionKind::Cargo), vec![root.join("ws")]);
    }

    #[test]
    fn target_contents_are_not_traversed() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("rs/Cargo.toml"));
        // A node_modules buried inside target must not become its own action;
        // deleting the target already covers it.
        touch(&root.join("rs/target/debug/build/x/node_modules/a.js"));

        let (actions, _) = discover_actions(&root);

        assert!(kinds_for(&actions, ActionKind::NodeModules).is_empty());
    }

    #[test]
    fn source_dirs_named_debug_are_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("tool/zig/lib/std/debug/Dwarf.zig"));
        touch(&root.join("out/debug/.fingerprint/x/hash"));

        let (actions, _) = discover_actions(&root);

        assert_eq!(
            kinds_for(&actions, ActionKind::Debug),
            vec![root.join("out/debug")]
        );
    }

    #[test]
    fn git_directories_are_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("proj/.git/objects/ab/cdef"));
        touch(&root.join("proj/.git/node_modules/should_not_match.js"));

        let (actions, _) = discover_actions(&root);

        assert!(actions.is_empty(), "unexpected actions: {actions:?}");
    }

    #[test]
    fn finds_tool_output_by_name_and_by_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("site/.next/cache/a"));
        touch(&root.join("site/.next-billing/BUILD_ID"));
        touch(&root.join("site/.next-notes/readme.md"));
        touch(&root.join("z/.zig-cache/o/x"));
        touch(&root.join("py/.venv-music/pyvenv.cfg"));
        touch(&root.join("py/venv/notes.txt"));
        touch(&root.join("rs/target-integration/.rustc_info.json"));
        touch(&root.join("rs/target-integration/CACHEDIR.TAG"));
        touch(&root.join("rs/target-wasm/wasm32-unknown-unknown/release/.fingerprint/x/hash"));
        touch(&root.join("rs/targets/notes.md"));
        let (actions, errors) = discover_actions(&root);
        assert!(errors.is_empty(), "{errors:?}");
        let found: Vec<_> = actions.iter().map(|a| (a.kind, a.path.strip_prefix(&root).unwrap().to_string_lossy().into_owned())).collect();
        assert!(found.contains(&(ActionKind::Cache, "site/.next".into())));
        assert!(found.contains(&(ActionKind::Cache, "site/.next-billing".into())));
        assert!(found.contains(&(ActionKind::Cache, "z/.zig-cache".into())));
        assert!(found.contains(&(ActionKind::PythonVenv, "py/.venv-music".into())));
        assert!(found.contains(&(ActionKind::Cache, "rs/target-integration".into())));
        assert!(found.contains(&(ActionKind::Cache, "rs/target-wasm".into())));
        assert!(!found.iter().any(|(_, p)| p == "rs/targets"));
        assert!(!found.iter().any(|(_, p)| p == "site/.next-notes" || p == "py/venv"), "{found:?}");
    }

    #[test]
    fn finds_nx_cmake_and_playwright_output_only_by_their_markers() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        touch(&root.join("mono/.nx/cache/123/out"));
        touch(&root.join("mono/.nx/workspace-data/graph.json"));
        touch(&root.join("mono/.nx/nxw.js"));
        touch(&root.join("mono/docs/cache/kept.md"));
        touch(&root.join("c/build/CMakeCache.txt"));
        touch(&root.join("c/build/CMakeFiles/x.o"));
        touch(&root.join("c/build-notes/readme.md"));
        touch(&root.join("insource/build/CMakeCache.txt"));
        touch(&root.join("insource/build/CMakeFiles/x.o"));
        touch(&root.join("insource/build/CMakeLists.txt"));
        touch(&root.join("gradle/build/libs/app.jar"));
        touch(&root.join("e2e/test-results/.last-run.json"));
        touch(&root.join("lab/test-results/run-7.csv"));
        let (actions, errors) = discover_actions(&root);
        assert!(errors.is_empty(), "{errors:?}");
        let mut found: Vec<_> = actions.iter().map(|a| a.path.strip_prefix(&root).unwrap().to_string_lossy().into_owned()).collect();
        found.sort();
        assert_eq!(found, ["c/build", "e2e/test-results", "mono/.nx/cache", "mono/.nx/workspace-data"]);
    }

    #[test]
    fn user_caches_cover_the_linux_stores() {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        for dir in [".cache/pnpm", ".cache/nix", ".cache/cargo-xwin", "go/pkg/mod", ".cargo/git/db"] {
            touch(&home.join(dir).join("x"));
        }
        touch(&home.join(".cache/ms-playwright/chromium/chrome"));
        touch(&home.join(".local/share/Trash/files/kept"));
        touch(&home.join("go/bin/tool"));
        let mut found: Vec<_> = user_cache_actions(&home).iter().map(|a| a.path.strip_prefix(&home).unwrap().to_string_lossy().into_owned()).collect();
        found.sort();
        assert_eq!(found, [".cache/cargo-xwin", ".cache/nix", ".cache/pnpm", ".cargo/git/db", "go/pkg/mod"]);
    }
}
