//! The implementation behind the `tree` binary — an interactive directory
//! visualizer for large polyglot repos.
//!
//! This library exists so the crate's own tests and benchmarks have something to
//! link against; `src/main.rs` is a thin entry point over [`run_cli`]. It is
//! **not** a general-purpose API: everything here is an internal detail of the
//! binary and carries no stability promise, so depend on it at your own risk.
//!
//! The directory is walked once into a navigable, sortable tree, then viewed
//! through swappable "lenses" (code lines, on-disk size, git churn, git status).
//! Each lens's data is computed lazily — the first time it is opened — and
//! cached for the session.

mod action;
mod app;
mod cli;
mod clipboard;
pub mod collect;
mod editor;
mod error;
mod event;
mod launch;
mod logging;
pub mod model;
mod pager;
mod scan;
mod tui;
mod ui;
mod version;
mod watch;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use app::App;
use cli::Command;
use collect::Nested;
use error::AppError;
use karet_filetype::IconStyle;
use model::Hidden;

/// Parse the command line and run whichever command it names, returning the
/// process exit code. The binary's `main` is a `#[tokio::main]` wrapper over this.
pub async fn run_cli() -> ExitCode {
    // Install color-eyre first; the terminal-restoring panic hook from
    // `ratatui::init()` must be installed *after* it (see `tui`).
    if let Err(err) = color_eyre::install() {
        eprintln!("{}: failed to install error handler: {err}", cli::BIN_NAME);
        return ExitCode::FAILURE;
    }

    match cli::parse(std::env::args().skip(1)) {
        Ok(Command::Version) => {
            println!("{}", version::long_version());
            ExitCode::SUCCESS
        }
        Ok(Command::Help) => {
            println!("{}", cli::usage());
            ExitCode::SUCCESS
        }
        Ok(Command::Run {
            dir,
            icons,
            hide,
            exclude,
            nested,
            no_git,
        }) => {
            let _log_guard = logging::init();
            let icons = cli::resolve_icons(icons, std::env::var(cli::ICONS_ENV).ok().as_deref());
            match run(dir, icons, hide, &exclude, nested, no_git).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    // Concise, chained message for expected errors; the
                    // color-eyre panic hook still gives rich reports for bugs.
                    eprintln!("{}: {err:#}", cli::BIN_NAME);
                    ExitCode::FAILURE
                }
            }
        }
        Err(err) => {
            eprintln!("{}: {err}\n\n{}", cli::BIN_NAME, cli::usage());
            // Conventional "usage error" exit code.
            ExitCode::from(2)
        }
    }
}

/// Validate the target directory and the `--exclude` paths, then run the TUI,
/// restoring the terminal on every exit path.
async fn run(
    dir: PathBuf,
    icons: IconStyle,
    hide: Hidden,
    exclude: &[PathBuf],
    nested: Nested,
    no_git: bool,
) -> color_eyre::Result<()> {
    let root = validate_dir(&dir)?;
    require_repo(&dir, &root, no_git)?;
    let excluded = exclude
        .iter()
        .map(|path| validate_exclude(&root, path))
        .collect::<Result<_, _>>()?;
    let label = root_label(&dir, &root);
    tracing::info!(target = %root.display(), "tree starting");

    ui::theme::set_icon_style(icons);
    let mut app = App::new(root, label);
    app.nested = nested;
    app.start_hidden = hide;
    app.start_excluded = excluded;
    // Images in the preview / reader use the Kitty graphics protocol where the
    // terminal speaks it and truecolor half-blocks everywhere else. Detection is
    // env-only — no stdin probe — so it never collides with crossterm's event
    // reader, the pitfall that made `ratatui-image`'s query picker freeze input.
    let mut terminal = tui::init()?;
    let result = event::run(&mut terminal, &mut app).await;
    tui::restore();
    result
}

/// Ensure `dir` exists and is a directory, returning its canonical path.
fn validate_dir(dir: &Path) -> color_eyre::Result<PathBuf> {
    if !dir.exists() {
        return Err(AppError::NotFound(dir.to_path_buf()).into());
    }
    if !dir.is_dir() {
        return Err(AppError::NotADirectory(dir.to_path_buf()).into());
    }
    Ok(std::fs::canonicalize(dir)?)
}

/// Refuse a `root` that is in no git repository, unless `--no-git` allows it.
/// `dir` is the same directory as the user spelled it, for the message.
fn require_repo(dir: &Path, root: &Path, no_git: bool) -> Result<(), AppError> {
    if no_git || collect::is_repo(root) {
        Ok(())
    } else {
        Err(AppError::NotARepo(dir.to_path_buf()))
    }
}

/// Resolve an `--exclude` path against the canonical `root`, returning it in the
/// form tree nodes are keyed by: relative to `root`, in on-disk spelling.
///
/// The root itself is refused along with paths outside it: it has no row, so
/// nothing could bring it back.
fn validate_exclude(root: &Path, path: &Path) -> Result<PathBuf, AppError> {
    let unreadable = |source| AppError::ExcludeUnreadable {
        path: path.to_path_buf(),
        source,
    };
    let joined = root.join(path);
    let resolved = match (joined.parent(), joined.file_name()) {
        // The tree shows a symlink to a file as itself, so only what leads to
        // one is resolved. It never shows one to a directory: that stands for
        // its target.
        (Some(parent), Some(name)) if joined.is_symlink() && !joined.is_dir() => {
            parent.canonicalize().map_err(unreadable)?.join(name)
        }
        _ => joined.canonicalize().map_err(unreadable)?,
    };
    match resolved.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => Ok(rel.to_path_buf()),
        _ => Err(AppError::ExcludeOutside {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        }),
    }
}

/// A friendly label for the tree root: the user's argument as given, except for
/// `.`/`./`, where the canonical directory name reads better.
fn root_label(original: &Path, canonical: &Path) -> String {
    let shown = original.to_string_lossy();
    if matches!(shown.as_ref(), "." | "./" | "") {
        canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| shown.into_owned())
    } else {
        shown.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A canonical temporary directory holding `root/docs/guide.md` and a
    /// sibling `outside/`, removed on drop.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tree-tui-exclude-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("root/docs")).expect("create the root");
            std::fs::create_dir_all(dir.join("outside")).expect("create the sibling");
            std::fs::write(dir.join("root/docs/guide.md"), "hi\n").expect("write a file");
            Self(dir.canonicalize().expect("canonicalize the fixture"))
        }

        fn exclude(&self, path: impl AsRef<Path>) -> Result<PathBuf, AppError> {
            validate_exclude(&self.0.join("root"), path.as_ref())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_root_outside_a_repository_needs_no_git() {
        let fixture = Fixture::new("no-repo");
        let root = fixture.0.join("root");
        if collect::is_repo(&root) {
            return; // the temp dir itself sits in a repository
        }
        let err = require_repo(Path::new("given"), &root, false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "not inside a git repository: given (pass --no-git to open it anyway)"
        );
        assert!(require_repo(&root, &root, true).is_ok());
    }

    #[test]
    fn any_directory_of_a_repository_is_a_valid_root() {
        let fixture = Fixture::new("repo");
        let root = fixture.0.join("root");
        gix::init(&root).expect("create a repository");
        for dir in [root.clone(), root.join("docs")] {
            assert!(require_repo(&dir, &dir, false).is_ok(), "{dir:?}");
        }
    }

    #[test]
    fn exclude_paths_resolve_to_tree_keys() {
        let fixture = Fixture::new("keys");
        for path in [
            "docs",
            "docs/",
            "./docs",
            "docs/../docs",
            "../root/docs",
            "docs/.",
        ] {
            assert_eq!(fixture.exclude(path).unwrap(), Path::new("docs"), "{path}");
        }
        assert_eq!(
            fixture.exclude("docs/guide.md").unwrap(),
            Path::new("docs/guide.md")
        );
        let absolute = fixture.0.join("root/docs");
        assert_eq!(fixture.exclude(absolute).unwrap(), Path::new("docs"));
    }

    #[test]
    fn exclude_rejects_a_missing_path() {
        let fixture = Fixture::new("missing");
        let err = fixture.exclude("nope").unwrap_err();
        assert!(
            matches!(&err, AppError::ExcludeUnreadable { source, .. }
                if source.kind() == std::io::ErrorKind::NotFound),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "cannot exclude nope");
    }

    #[test]
    fn exclude_rejects_the_root_and_anything_outside_it() {
        let fixture = Fixture::new("outside");
        for path in ["", ".", "docs/..", "..", "../outside", "/"] {
            let err = fixture.exclude(path).unwrap_err();
            assert!(
                matches!(err, AppError::ExcludeOutside { .. }),
                "{path:?} gave {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn exclude_keeps_a_file_symlink_and_follows_a_directory_one() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("links");
        let root = fixture.0.join("root");
        symlink("docs/guide.md", root.join("file")).expect("link a file");
        symlink("gone", root.join("broken")).expect("link nothing");
        symlink("docs", root.join("dir")).expect("link a directory");
        symlink("../outside", root.join("away")).expect("link outside");

        assert_eq!(fixture.exclude("file").unwrap(), Path::new("file"));
        assert_eq!(fixture.exclude("broken").unwrap(), Path::new("broken"));
        assert_eq!(fixture.exclude("dir/").unwrap(), Path::new("docs"));
        assert_eq!(
            fixture.exclude("dir/guide.md").unwrap(),
            Path::new("docs/guide.md")
        );
        assert!(matches!(
            fixture.exclude("away"),
            Err(AppError::ExcludeOutside { .. })
        ));
    }
}
