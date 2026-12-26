//! Turns the log paths from the command line into files to parse, and explains
//! a run that found no plans. Nothing here is dropped silently: a path that
//! cannot be read is reported, because an empty result looks like a healthy one.

use pg_plansight_core::{LogFileProbe, probe_log_file};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// A path that was requested (or found in a requested directory) and could not
/// be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputError {
    pub path: PathBuf,
    pub error: String,
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot read {}: {}", self.path.display(), self.error)
    }
}

#[derive(Debug, Clone, Default)]
pub struct LogInputs {
    pub files: Vec<PathBuf>,
    pub errors: Vec<InputError>,
}

impl LogInputs {
    /// Expand directories recursively. Files of one directory are in name order,
    /// so that rotated logs are read in the same order on every run.
    pub fn expand(paths: &[PathBuf]) -> Self {
        let mut inputs = Self::default();
        let mut visited = HashSet::new();
        for path in paths {
            match std::fs::canonicalize(path) {
                Ok(resolved) => inputs.add(&resolved, &mut visited),
                Err(error) => inputs.fail(path, &error),
            }
        }
        inputs
    }

    fn fail(&mut self, path: &Path, error: &io::Error) {
        self.errors.push(InputError {
            path: path.to_path_buf(),
            error: error.to_string(),
        });
    }

    fn add(&mut self, path: &Path, visited: &mut HashSet<PathBuf>) {
        if !path.is_dir() {
            self.files.push(path.to_path_buf());
            return;
        }
        // A symlink to a parent directory must not recurse forever.
        match std::fs::canonicalize(path) {
            Ok(resolved) => {
                if !visited.insert(resolved) {
                    return;
                }
            }
            Err(error) => return self.fail(path, &error),
        }
        let mut entries = match std::fs::read_dir(path)
            .and_then(|dir| dir.map(|e| Ok(e?.path())).collect::<io::Result<Vec<_>>>())
        {
            Ok(entries) => entries,
            Err(error) => return self.fail(path, &error),
        };
        entries.sort();
        for entry in entries {
            match std::fs::metadata(&entry) {
                Ok(_) => self.add(&entry, visited),
                // A dangling symlink, or a file that log rotation just removed.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => self.fail(&entry, &error),
            }
        }
    }
}

/// Why files that were read without an error gave no plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoPlansReason {
    /// The files have no content.
    Empty,
    /// No file has a line in the PostgreSQL log format.
    NotPostgresLog,
    /// The files are PostgreSQL logs, but have no plan in the requested range.
    NoPlansLogged { date_filter: bool },
}

impl NoPlansReason {
    pub fn diagnose(files: &[PathBuf], date_filter: bool) -> Self {
        let mut reason = Self::Empty;
        for file in files {
            match probe_log_file(file) {
                Ok(LogFileProbe::LogLines) => return Self::NoPlansLogged { date_filter },
                Ok(LogFileProbe::NoLogLines) => reason = Self::NotPostgresLog,
                // The parser already reported a file that it could not read.
                Ok(LogFileProbe::Empty) | Err(_) => {}
            }
        }
        reason
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "The log files are empty.",
            Self::NotPostgresLog => {
                "No line starts with a timestamp, so this does not look like a PostgreSQL log. \
                 log_line_prefix must start with %m or %t (for example '%m [%p] '), and only the \
                 stderr log format is supported."
            }
            Self::NoPlansLogged { date_filter: false } => {
                "The log has no auto_explain plans. Check that auto_explain is in \
                 shared_preload_libraries and that auto_explain.log_min_duration is not -1."
            }
            Self::NoPlansLogged { date_filter: true } => {
                "The log has no auto_explain plans between --since and --until. Try a wider range. \
                 If that does not help, check that auto_explain is in shared_preload_libraries and \
                 that auto_explain.log_min_duration is not -1."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn missing_paths_are_reported_and_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let good = write(dir.path(), "a.log", "x\n");
        let missing = dir.path().join("missing.log");
        let inputs = LogInputs::expand(&[missing.clone(), good.clone()]);
        assert_eq!(inputs.files, [std::fs::canonicalize(good).unwrap()]);
        assert_eq!(inputs.errors.len(), 1);
        assert_eq!(inputs.errors[0].path, missing);
    }

    #[test]
    fn directories_expand_in_name_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["c.log", "a.log", "b.log"] {
            write(dir.path(), name, "");
        }
        let inputs = LogInputs::expand(&[dir.path().to_path_buf()]);
        let names: Vec<_> = inputs
            .files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["a.log", "b.log", "c.log"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cycle_ends_and_a_dangling_link_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.log", "");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink("gone", dir.path().join("dangling")).unwrap();
        let inputs = LogInputs::expand(&[dir.path().to_path_buf()]);
        assert_eq!(inputs.files.len(), 1);
        assert!(inputs.errors.is_empty());
    }

    #[test]
    fn diagnosis_separates_the_causes() {
        let dir = tempfile::tempdir().unwrap();
        let empty = write(dir.path(), "empty.log", "");
        let other = write(dir.path(), "other.log", "[1] LOG:  hello\n");
        let log = write(
            dir.path(),
            "pg.log",
            "garbage\n2025-01-15 10:00:00.000 UTC [1] LOG:  ready\n",
        );
        let diagnose = |files: &[&PathBuf]| {
            let files: Vec<_> = files.iter().map(|p| p.to_path_buf()).collect();
            NoPlansReason::diagnose(&files, false)
        };
        assert_eq!(diagnose(&[&empty]), NoPlansReason::Empty);
        assert_eq!(diagnose(&[&empty, &other]), NoPlansReason::NotPostgresLog);
        assert_eq!(
            diagnose(&[&other, &log]),
            NoPlansReason::NoPlansLogged { date_filter: false }
        );
    }
}
