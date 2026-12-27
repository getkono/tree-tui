//! Typed application errors. Used with `thiserror` inside modules; converted to
//! `color_eyre::Report` at the `main` boundary.

use std::path::PathBuf;

/// Errors surfaced to the user before/around the TUI.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// The target path does not exist.
    #[error("path does not exist: {0}")]
    NotFound(PathBuf),
    /// The target path exists but is not a directory.
    #[error("not a directory: {0}")]
    NotADirectory(PathBuf),
    /// The target directory is in no git repository, and `--no-git` was absent.
    #[error("not inside a git repository: {0} (pass --no-git to open it anyway)")]
    NotARepo(PathBuf),
    /// An `--exclude` path does not exist under the target, or cannot be read.
    #[error("cannot exclude {path}")]
    ExcludeUnreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// An `--exclude` path exists but is not below the target directory.
    #[error("cannot exclude {path}: not inside {root}")]
    ExcludeOutside { path: PathBuf, root: PathBuf },
}
