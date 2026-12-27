//! Strict command-line parsing: `tree [dir]` plus `--icons`, `--hide`,
//! `-e/--exclude`, `--worktrees`, `--submodules`, `--no-git`, `-V/--version`,
//! and `-h/--help`.
//!
//! The grammar is intentionally tight — at most one positional directory
//! (defaulting to `.`), no unknown flags, no extra positionals. Anything else is
//! a [`CliError`] that `main` renders to stderr alongside [`usage`] with a
//! non-zero exit code. Parsing is pure (no filesystem or environment access) so
//! it is trivially unit-testable: `--icons` parses to an `Option`, and
//! [`resolve_icons`] folds in the environment separately. The directory and the
//! `--exclude` paths are validated by `run_cli`.

use std::path::PathBuf;

use karet_filetype::IconStyle;

use crate::collect::Nested;
use crate::model::{Facet, Hidden};

/// Environment variable consulted when `--icons` is absent.
pub const ICONS_ENV: &str = "TREE_TUI_ICONS";

/// The glyph tier used when neither `--icons` nor [`ICONS_ENV`] picks one.
///
/// Unicode rather than karet's own `IconStyle::default()` (Nerd Font): the
/// richer tier needs a patched font and renders as tofu without one, and the
/// default is what a first run lands on. `--icons nerd` is one flag away.
pub const DEFAULT_ICONS: IconStyle = IconStyle::Unicode;

/// The user-facing binary name, used in usage text and the `-V` report.
pub const BIN_NAME: &str = "tree";

/// A fully parsed invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Render the interactive directory visualizer for `dir`.
    Run {
        dir: PathBuf,
        /// The glyph tier from `--icons`, or `None` to fall back (see
        /// [`resolve_icons`]).
        icons: Option<IconStyle>,
        /// The line facets hidden from the code lens at startup (`--hide`).
        hide: Hidden,
        /// The paths excluded from the totals at startup (`--exclude`), as
        /// given: relative to `dir`, not to the working directory.
        exclude: Vec<PathBuf>,
        /// The nested checkouts to walk into (`--worktrees`, `--submodules`).
        nested: Nested,
        /// Whether `dir` may lie outside any git repository (`--no-git`).
        no_git: bool,
    },
    /// Print the version / build report and exit.
    Version,
    /// Print usage and exit.
    Help,
}

/// A command-line parsing failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    /// More than one positional argument was supplied.
    #[error("unexpected extra argument: {0:?}")]
    ExtraArg(String),
    /// An unrecognized flag was supplied.
    #[error("unknown flag: {0}")]
    UnknownFlag(String),
    /// A flag that takes a value was supplied without one.
    #[error("{0} needs a value")]
    MissingValue(&'static str),
    /// A flag's value was not one this flag accepts.
    #[error("invalid value for {flag}: {value:?} (expected {expected})")]
    BadValue {
        flag: &'static str,
        value: String,
        /// The accepted values, as listed in the message.
        expected: String,
    },
}

/// Resolve the icon tier: the `--icons` flag wins, then `TREE_TUI_ICONS`, then
/// [`DEFAULT_ICONS`].
///
/// An unrecognized environment value is ignored rather than fatal — a stale
/// shell export should not stop the tool from starting, whereas a mistyped flag
/// (rejected in [`parse`]) should be reported.
#[must_use]
pub fn resolve_icons(flag: Option<IconStyle>, env: Option<&str>) -> IconStyle {
    flag.or_else(|| env.and_then(IconStyle::from_name))
        .unwrap_or(DEFAULT_ICONS)
}

/// Parse arguments (everything after `argv[0]`).
///
/// `-V`/`-h` are terminal: they win as soon as they are seen, regardless of
/// surrounding positionals. The one exception is the position right after a flag
/// that takes a value, which is read as that value (so `tree --icons -h` reports
/// a bad value rather than printing help). The directory is optional and defaults
/// to `.`, so bare `tree` is equivalent to `tree .`.
pub fn parse<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut dir: Option<String> = None;
    let mut icons: Option<IconStyle> = None;
    let mut hide = Hidden::default();
    let mut exclude = Vec::new();
    let mut nested = Nested::default();
    let mut no_git = false;
    let mut args = args.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-V" | "--version" => return Ok(Command::Version),
            "-h" | "--help" => return Ok(Command::Help),
            // `--icons nerd` and `--icons=nerd` are both accepted.
            "--icons" => {
                let value = args.next().ok_or(CliError::MissingValue("--icons"))?;
                icons = Some(icon_style(&value)?);
            }
            s if s.starts_with("--icons=") => {
                icons = Some(icon_style(&s["--icons=".len()..])?);
            }
            // `--hide test,blank`, `--hide=comment`; repeatable, and additive.
            "--hide" => {
                let value = args.next().ok_or(CliError::MissingValue("--hide"))?;
                hide_facets(&value, &mut hide)?;
            }
            s if s.starts_with("--hide=") => hide_facets(&s["--hide=".len()..], &mut hide)?,
            // `-e docs`, `--exclude docs`, `--exclude=docs`; repeatable, one path
            // each — a comma is an ordinary character in a file name.
            "-e" | "--exclude" => {
                let flag = if arg == "-e" { "-e" } else { "--exclude" };
                let value = args.next().ok_or(CliError::MissingValue(flag))?;
                exclude.push(PathBuf::from(value));
            }
            s if s.starts_with("--exclude=") => {
                exclude.push(PathBuf::from(&s["--exclude=".len()..]));
            }
            "--worktrees" => nested.worktrees = true,
            "--submodules" => nested.submodules = true,
            "--no-git" => no_git = true,
            s if s.starts_with('-') && s != "-" => return Err(CliError::UnknownFlag(arg)),
            _ if dir.is_some() => return Err(CliError::ExtraArg(arg)),
            _ => dir = Some(arg),
        }
    }
    Ok(Command::Run {
        dir: PathBuf::from(dir.unwrap_or_else(|| ".".to_string())),
        icons,
        hide,
        exclude,
        nested,
        no_git,
    })
}

/// Parse an `--icons` value, reporting the accepted names on a miss.
fn icon_style(value: &str) -> Result<IconStyle, CliError> {
    IconStyle::from_name(value).ok_or_else(|| CliError::BadValue {
        flag: "--icons",
        value: value.to_string(),
        expected: "nerd, unicode, or ascii".to_string(),
    })
}

/// Add the facets named in a comma-separated `--hide` value to `hide`. An
/// unknown name is reported with the accepted ones.
fn hide_facets(value: &str, hide: &mut Hidden) -> Result<(), CliError> {
    for name in value.split(',') {
        let facet = Facet::from_label(name.trim()).ok_or_else(|| CliError::BadValue {
            flag: "--hide",
            value: name.trim().to_string(),
            expected: Facet::ALL
                .into_iter()
                .map(Facet::label)
                .collect::<Vec<_>>()
                .join(", "),
        })?;
        hide.insert(facet);
    }
    Ok(())
}

/// The multi-line usage string.
pub fn usage() -> String {
    let hide = Facet::ALL
        .into_iter()
        .map(Facet::label)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{BIN_NAME} — interactive directory visualizer (code, size, git)\n\
         \n\
         usage:\n  \
           {BIN_NAME} [dir]           explore [dir] (default: .) through swappable lenses\n  \
           {BIN_NAME} --icons <tier>  glyph tier: unicode (default), nerd, or ascii\n  \
           {BIN_NAME} --hide <list>   hide line facets from the code lens ({hide}), comma-separated\n  \
           {BIN_NAME} -e <path>       leave <path>, relative to [dir], out of the totals (also --exclude); repeatable\n  \
           {BIN_NAME} --worktrees     include linked git worktrees nested in [dir]\n  \
           {BIN_NAME} --submodules    include submodules and other repositories nested in [dir]\n  \
           {BIN_NAME} --no-git        allow a [dir] that is not in a git repository\n  \
           {BIN_NAME} -V, --version   print version and build info\n  \
           {BIN_NAME} -h, --help      print this help\n\
         \n\
         {BIN_NAME} reads {ICONS_ENV} when --icons is absent."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, CliError> {
        parse(args.iter().map(|s| s.to_string()))
    }

    /// `Command::Run` for `dir` with no `--icons`.
    fn run(dir: &str) -> Command {
        Command::Run {
            dir: dir.into(),
            icons: None,
            hide: Hidden::default(),
            exclude: Vec::new(),
            nested: Nested::default(),
            no_git: false,
        }
    }

    /// `Command::Run` for `dir` with only `--exclude` paths.
    fn run_excluding(dir: &str, paths: &[&str]) -> Command {
        Command::Run {
            dir: dir.into(),
            icons: None,
            hide: Hidden::default(),
            exclude: paths.iter().map(PathBuf::from).collect(),
            nested: Nested::default(),
            no_git: false,
        }
    }

    #[test]
    fn exclude_takes_a_path_in_every_form_on_either_side_of_the_dir() {
        for flag in [
            &["-e", "docs/"][..],
            &["--exclude", "docs/"],
            &["--exclude=docs/"],
        ] {
            let expected = run_excluding("src", &["docs/"]);
            assert_eq!(parse_args(&[flag, &["src"]].concat()).unwrap(), expected);
            assert_eq!(parse_args(&[&["src"], flag].concat()).unwrap(), expected);
        }
    }

    #[test]
    fn exclude_repeats_and_takes_one_path_per_use() {
        assert_eq!(
            parse_args(&["-e", "a", "--exclude=b,c", "--exclude", "-h"]).unwrap(),
            run_excluding(".", &["a", "b,c", "-h"])
        );
    }

    #[test]
    fn exclude_rejects_a_missing_value() {
        for flag in ["-e", "--exclude"] {
            assert_eq!(
                parse_args(&["src", flag]),
                Err(CliError::MissingValue(flag))
            );
        }
    }

    #[test]
    fn git_scope_flags_combine_on_either_side_of_the_dir() {
        for (args, worktrees, submodules, no_git) in [
            (&["src"][..], false, false, false),
            (&["--worktrees", "src"], true, false, false),
            (&["src", "--submodules"], false, true, false),
            (&["src", "--no-git"], false, false, true),
            (
                &["--no-git", "--worktrees", "src", "--submodules"],
                true,
                true,
                true,
            ),
        ] {
            assert_eq!(
                parse_args(args).unwrap(),
                Command::Run {
                    dir: "src".into(),
                    icons: None,
                    hide: Hidden::default(),
                    exclude: Vec::new(),
                    nested: Nested {
                        worktrees,
                        submodules,
                    },
                    no_git,
                },
                "{args:?}"
            );
        }
    }

    fn hidden(facets: &[Facet]) -> Hidden {
        let mut hide = Hidden::default();
        for &facet in facets {
            hide.insert(facet);
        }
        hide
    }

    #[test]
    fn hide_takes_a_list_either_way_and_repeats() {
        let both = Command::Run {
            dir: "src".into(),
            icons: None,
            hide: hidden(&[Facet::Comment, Facet::Blank]),
            exclude: Vec::new(),
            nested: Nested::default(),
            no_git: false,
        };
        assert_eq!(
            parse_args(&["--hide", "comment,blank", "src"]).unwrap(),
            both
        );
        assert_eq!(
            parse_args(&["src", "--hide=blank", "--hide", "comment"]).unwrap(),
            both
        );
        assert_eq!(
            parse_args(&["--hide", "blank, blank", "src"]).unwrap(),
            Command::Run {
                dir: "src".into(),
                icons: None,
                hide: hidden(&[Facet::Blank]),
                exclude: Vec::new(),
                nested: Nested::default(),
                no_git: false,
            }
        );
    }

    #[test]
    fn hide_rejects_a_missing_or_unknown_facet() {
        assert_eq!(
            parse_args(&["--hide"]),
            Err(CliError::MissingValue("--hide"))
        );
        for bad in ["tests", "", "comment,nope"] {
            let err = parse_args(&["--hide", bad]).unwrap_err();
            assert!(
                matches!(&err, CliError::BadValue { flag: "--hide", expected, .. }
                    if expected == "test, generated, bench, comment, blank"),
                "{bad:?} gave {err:?}"
            );
        }
    }

    #[test]
    fn parses_a_directory() {
        assert_eq!(parse_args(&["src"]).unwrap(), run("src"));
    }

    #[test]
    fn icons_flag_takes_a_value_either_way() {
        for args in [&["--icons", "ascii"][..], &["--icons=ascii"][..]] {
            assert_eq!(
                parse_args(args).unwrap(),
                Command::Run {
                    dir: ".".into(),
                    icons: Some(IconStyle::Ascii),
                    hide: Hidden::default(),
                    exclude: Vec::new(),
                    nested: Nested::default(),
                    no_git: false,
                }
            );
        }
    }

    #[test]
    fn icons_rejects_a_missing_or_unknown_value() {
        assert_eq!(
            parse_args(&["--icons"]),
            Err(CliError::MissingValue("--icons"))
        );
        assert_eq!(
            parse_args(&["--icons", "emoji"]),
            Err(CliError::BadValue {
                flag: "--icons",
                value: "emoji".to_string(),
                expected: "nerd, unicode, or ascii".to_string(),
            })
        );
    }

    #[test]
    fn icons_resolve_flag_then_env_then_default() {
        assert_eq!(
            resolve_icons(Some(IconStyle::Ascii), Some("unicode")),
            IconStyle::Ascii
        );
        assert_eq!(resolve_icons(None, Some("unicode")), IconStyle::Unicode);
        // The default is ours, not karet's `IconStyle::default()` — the rich
        // tier is tofu without a patched font.
        assert_eq!(resolve_icons(None, None), IconStyle::Unicode);
        // ...but the environment still reaches it.
        assert_eq!(resolve_icons(None, Some("nerd")), IconStyle::NerdFont);
        // A stale export must not stop the tool from starting.
        assert_eq!(resolve_icons(None, Some("bogus")), IconStyle::Unicode);
    }

    #[test]
    fn version_flags() {
        assert_eq!(parse_args(&["-V"]).unwrap(), Command::Version);
        assert_eq!(parse_args(&["--version"]).unwrap(), Command::Version);
    }

    #[test]
    fn help_flags() {
        assert_eq!(parse_args(&["-h"]).unwrap(), Command::Help);
        assert_eq!(parse_args(&["--help"]).unwrap(), Command::Help);
    }

    #[test]
    fn terminal_flag_wins_over_positional() {
        assert_eq!(parse_args(&["src", "-V"]).unwrap(), Command::Version);
    }

    #[test]
    fn missing_dir_defaults_to_cwd() {
        assert_eq!(parse_args(&[]).unwrap(), run("."));
    }

    #[test]
    fn extra_positional_is_an_error() {
        assert_eq!(
            parse_args(&["a", "b"]),
            Err(CliError::ExtraArg("b".to_string()))
        );
    }

    #[test]
    fn unknown_flag_is_an_error() {
        assert_eq!(
            parse_args(&["--nope"]),
            Err(CliError::UnknownFlag("--nope".to_string()))
        );
    }
}
