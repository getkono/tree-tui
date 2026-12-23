//! The code lens collector: per-file line counts, keyed by relative path.
//!
//! hangshu does the counting, over exactly the files the walk found. What is
//! decided here is only what counts and what a failure means:
//!
//! - A notebook counts by its cells, not by the JSON (and the output) around
//!   them.
//! - A file that could not be read makes the result inaccurate. One gone since
//!   the walk does not: the watcher's rescan is already on its way.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hangshu::{Counter, Skip};

use crate::model::CodeData;

/// Count the lines of every file in `files` (relative to `root`) whose language
/// is known, returning per-file code data and whether any could not be read.
pub fn collect_code(root: &Path, files: &[PathBuf]) -> (HashMap<PathBuf, CodeData>, bool) {
    let counter = Counter::new().cells_only(true);
    let report = counter.count_files(root, files);

    let mut inaccurate = false;
    for (path, skip) in &report.skipped {
        if let Skip::Unreadable(error) = skip
            && !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
        {
            tracing::debug!(path = %path.display(), %error, "unreadable source file");
            inaccurate = true;
        }
    }
    let files = report
        .files
        .into_iter()
        .map(|file| {
            let data = CodeData {
                tally: file.tally().clone(),
                primary_lang: Some(file.language),
            };
            (file.path, data)
        })
        .collect();
    (files, inaccurate)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use hangshu::Roles;

    use crate::model::{CodeData, Facet, Hidden};

    /// A scratch directory for collector tests.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tree-tui-code-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create the temp root");
            Self(dir)
        }

        fn write(&self, rel: &str, body: impl AsRef<[u8]>) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create a fixture dir");
            }
            std::fs::write(path, body).expect("write a fixture file");
        }

        fn collect(&self, files: &[&str]) -> (super::HashMap<PathBuf, CodeData>, bool) {
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            super::collect_code(&self.0, &files)
        }

        /// Write one file and count it.
        fn count(&self, rel: &str, body: impl AsRef<[u8]>) -> CodeData {
            self.write(rel, body);
            let (mut counted, inaccurate) = self.collect(&[rel]);
            assert!(!inaccurate);
            counted.remove(Path::new(rel)).expect("the file is counted")
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `(code, comments, blanks)`.
    fn kinds(data: &CodeData) -> (u64, u64, u64) {
        let counts = data.total();
        (counts.code, counts.comments, counts.blanks)
    }

    /// The lines left when `facet` is hidden.
    fn without(data: &CodeData, facet: Facet) -> u64 {
        let mut hidden = Hidden::default();
        hidden.insert(facet);
        data.visible(hidden.roles()).lines()
    }

    #[test]
    fn whitespace_and_bare_markers_are_blank() {
        let root = TempRoot::new("blank");
        let text =
            "//! Crate.\n\n/// One.\n///\n/*\n *\n   \n * x\n */\nfn main() {}\n//\n\u{a0}\n";
        assert_eq!(kinds(&root.count("a.rs", text)), (1, 5, 6));
    }

    #[test]
    fn docstrings_are_comments() {
        let root = TempRoot::new("docstring");
        let text = "def f():\n    \"\"\"Doc.\n\n    More.\n    \"\"\"\n    return 1\n";
        assert_eq!(kinds(&root.count("a.py", text)), (2, 3, 1));
    }

    #[test]
    fn notebooks_count_by_their_cells() {
        let root = TempRoot::new("notebook");
        let text = "{\n \"cells\": [\n  {\n   \"cell_type\": \"code\",\n   \"outputs\": [\n    {\"text\": [\"9\"]}\n   ],\n   \"source\": [\n    \"# c\\n\",\n    \"x = 1\"\n   ]\n  }\n ],\n \"metadata\": {\"language_info\": {\"name\": \"python\"}},\n \"nbformat\": 4\n}\n";
        assert_eq!(kinds(&root.count("a.ipynb", text)), (1, 1, 0));
    }

    /// Embedded code counts under its own language, while the file keeps the
    /// one it was detected as, even when it holds fewer of the lines.
    #[test]
    fn embedded_languages_leave_the_files_own_language() {
        let root = TempRoot::new("embedded");
        let data = root.count(
            "r.md",
            "# T\n\n```rust\nfn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n```\n",
        );
        assert_eq!(data.primary_lang.unwrap().name(), "Markdown");
        let langs: Vec<_> = data
            .counted_langs(Hidden::default())
            .into_iter()
            .map(|(lang, lines)| (lang.name(), lines))
            .collect();
        assert_eq!(langs, [("Markdown", 4), ("Rust", 4)]);
    }

    #[test]
    fn pkl_is_a_language() {
        let root = TempRoot::new("pkl");
        let data = root.count("config.pkl", "// line\nname = #\"a // b\"#\n");
        assert_eq!(data.primary_lang.unwrap().name(), "Pkl");
        assert_eq!(kinds(&data), (1, 1, 0));
    }

    /// Each facet that hides whole lines finds the role hangshu gives them.
    #[test]
    fn every_role_answers_to_its_facet() {
        let root = TempRoot::new("roles");
        let line = "fn a() {}\n";
        for (rel, text, facet) in [
            ("tests/a.rs", line, Facet::Test),
            ("benches/a.rs", line, Facet::BenchExample),
            ("examples/a.rs", line, Facet::BenchExample),
            ("Cargo.lock", "version = 4\n", Facet::Generated),
            ("gen.rs", "// @generated\n", Facet::Generated),
        ] {
            let data = root.count(rel, text);
            for other in [Facet::Test, Facet::BenchExample, Facet::Generated] {
                assert_eq!(
                    without(&data, other) == 0,
                    other == facet,
                    "{rel}: {other:?}"
                );
            }
        }
    }

    #[test]
    fn a_line_with_two_roles_is_hidden_once() {
        let root = TempRoot::new("overlap");
        let data = root.count(
            "benches/walk.rs",
            "fn bench() {}\n\n#[test]\nfn sanity() {}\n",
        );
        assert_eq!(data.total().lines(), 4);
        assert_eq!(without(&data, Facet::BenchExample), 0);
        assert_eq!(without(&data, Facet::Test), 2);
        assert_eq!(data.visible(Roles::TEST | Roles::BENCH).lines(), 0);
    }

    /// What only another file can say reaches the file it is about: a test
    /// module's declaration, and `.gitattributes`.
    #[test]
    fn files_are_marked_by_other_files() {
        let root = TempRoot::new("marked");
        root.write(".gitattributes", "api/** linguist-generated\n");
        root.write("api/client.rs", "pub fn call() {}\n");
        root.write("src/lib.rs", "pub fn a() {}\n#[cfg(test)]\nmod checks;\n");
        root.write("src/checks.rs", "fn t() {}\n");
        root.write("src/other.rs", "pub fn o() {}\n");
        let (counted, _) = root.collect(&[
            ".gitattributes",
            "api/client.rs",
            "src/lib.rs",
            "src/checks.rs",
            "src/other.rs",
        ]);
        let left = |rel: &str, facet| without(&counted[Path::new(rel)], facet);
        assert_eq!(left("api/client.rs", Facet::Generated), 0);
        assert_eq!(left("src/other.rs", Facet::Generated), 1);
        assert_eq!(left("src/lib.rs", Facet::Test), 1);
        assert_eq!(left("src/checks.rs", Facet::Test), 0);
        assert_eq!(left("src/other.rs", Facet::Test), 1);
    }

    /// The collector counts exactly the files it is handed: a gitignored file
    /// the walk unions in from the index and one in a dot-directory are
    /// counted, and nothing it was not handed (like `.git`) is.
    #[test]
    fn counts_exactly_the_walked_files() {
        let root = TempRoot::new("walked");
        root.write(".gitignore", "gen/\n");
        root.write("gen/forced.rs", "fn forced() {}\n");
        root.write(".github/ci.yml", "on: push\n");
        root.write("src/main.rs", "fn main() {}\n");
        root.write(".git/hooks/pre-commit", "#!/bin/sh\necho hi\n");
        let files = [".github/ci.yml", "gen/forced.rs", "src/main.rs"];

        let (counted, inaccurate) = root.collect(&files);
        let mut keys: Vec<_> = counted.keys().map(|key| key.to_str().unwrap()).collect();
        keys.sort_unstable();
        assert_eq!(keys, files);
        assert!(!inaccurate);
    }

    #[test]
    fn utf16_files_are_decoded() {
        let root = TempRoot::new("utf16");
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "fn main() {}\n\n// c\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(kinds(&root.count("a.rs", bytes)), (1, 1, 1));
    }

    /// A file removed since the walk is skipped, not an error: the watcher's
    /// rescan is already on its way.
    #[test]
    fn a_file_gone_since_the_walk_is_skipped() {
        let root = TempRoot::new("missing");
        root.write("dir", "a file where a directory was\n");
        let (counted, inaccurate) = root.collect(&["gone.rs", "dir/a.rs"]);
        assert!(counted.is_empty());
        assert!(!inaccurate);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_marks_the_result_inaccurate() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new("unreadable");
        root.write("locked.rs", "fn main() {}\n");
        let path = root.0.join("locked.rs");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&path).is_ok() {
            return; // running as root: permissions do not bind, nothing to test
        }
        let (counted, inaccurate) = root.collect(&["locked.rs"]);
        assert!(counted.is_empty());
        assert!(inaccurate);
    }

    /// A link to a counted file would count it twice, and a dangling one is
    /// not an error.
    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_counted() {
        let root = TempRoot::new("symlinks");
        root.write("real.rs", "fn main() {}\n");
        std::os::unix::fs::symlink(root.0.join("real.rs"), root.0.join("link.rs")).unwrap();
        std::os::unix::fs::symlink(root.0.join("missing/x.json"), root.0.join("dangling.json"))
            .unwrap();
        let (counted, inaccurate) = root.collect(&["real.rs", "link.rs", "dangling.json"]);
        let keys: Vec<_> = counted.keys().cloned().collect();
        assert_eq!(keys, [PathBuf::from("real.rs")]);
        assert!(!inaccurate);
    }
}
