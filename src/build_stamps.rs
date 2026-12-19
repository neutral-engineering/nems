//! The decisions `build.rs` makes that can be wrong without anything
//! failing: whether the site build is ours to run at all ([`Mode`]),
//! whether each step of it still stands ([`Step`], hashed by [`Fnv`]), and
//! what version a checkout stamps ([`git_version`]). Wrong, they embed a
//! stale site, run vite on every build, or stamp someone else's sha, and
//! the build still succeeds.
//!
//! This is not a module of the crate (`lib.rs` has no `mod` line for it).
//! `build.rs` and `tests/build_stamps.rs` each include it with `#[path]`,
//! because cargo never runs a build script's own `#[test]`s. It lives under
//! `src/` so that every Dockerfile stage that copies `build.rs` has it
//! already: they all `COPY src`.
//!
//! Compiled into two crates, it keeps to what both have: std only, and
//! never the `app_crate` cfg. It prints no cargo directives either: what
//! cargo should watch or warn about is `build.rs`'s to say, and only a
//! build script's stdout means anything to cargo. What it decides goes to
//! stderr, which `cargo build -vv` shows.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Whose job `www/build` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Ours: install and run vite, each only when stale.
    Build,
    /// `NEMS_SKIP_SITE_BUILD`: someone else's; embed what is there.
    Skip,
}

impl Mode {
    /// `NEMS_SKIP_SITE_BUILD`, read as nems reads its own boolean env
    /// vars (clap's "boolish" words): unset, empty or false-ish builds.
    /// Anything else stops the build: a typo must not quietly pick one.
    pub(crate) fn from_env() -> Self {
        Mode::parse(std::env::var_os("NEMS_SKIP_SITE_BUILD").as_deref())
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`Mode::from_env`] for a value already read (`None`: unset). Apart
    /// from the environment so that a test can try every word without
    /// `set_var`, which races the other test threads.
    pub(crate) fn parse(raw: Option<&OsStr>) -> Result<Self, BadMode> {
        let Some(raw) = raw else {
            return Ok(Mode::Build);
        };
        let Some(raw) = raw.to_str() else {
            return Err(BadMode::NotUnicode(raw.to_owned()));
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "f" | "no" | "n" | "off" => Ok(Mode::Build),
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(Mode::Skip),
            other => Err(BadMode::Unknown(other.to_string())),
        }
    }
}

/// A `NEMS_SKIP_SITE_BUILD` that says neither yes nor no. Its `Display`
/// is written out by hand because this file is std only (see the module
/// docs).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BadMode {
    NotUnicode(OsString),
    /// Trimmed and lowercased, as it was compared.
    Unknown(String),
}

impl fmt::Display for BadMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BadMode::NotUnicode(v) => {
                write!(
                    f,
                    "NEMS_SKIP_SITE_BUILD={v:?} isn't 1/true/yes or 0/false/no"
                )
            }
            BadMode::Unknown(v) => write!(
                f,
                "NEMS_SKIP_SITE_BUILD={v:?}: set it to 1 (true, yes) to skip the site \
                 build, or 0 (false, no, or unset) to run it"
            ),
        }
    }
}

/// One skippable step of the site build, and where its stamp lives.
pub(crate) struct Step<'a> {
    pub(crate) what: &'static str,
    pub(crate) stamp: PathBuf,
    pub(crate) root: &'a Path,
    /// What the step writes, relative to `root`.
    pub(crate) output: &'a [&'a str],
}

/// Whether a step's last run still stands, and if not, why not.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh,
    /// Never ran in this target dir (first build, new profile, `cargo clean`),
    /// or the last run failed partway.
    NoStamp,
    InputsChanged,
    /// Replaced or removed since the step wrote it — by hand, or by another
    /// profile's build.
    OutputChanged,
}

impl Freshness {
    pub(crate) fn is_fresh(&self) -> bool {
        match self {
            Freshness::Fresh => true,
            Freshness::NoStamp | Freshness::InputsChanged | Freshness::OutputChanged => false,
        }
    }
}

/// A step's record of its last successful run.
struct Stamp {
    inputs: Fingerprint,
    output: Fingerprint,
}

impl Step<'_> {
    pub(crate) fn freshness(&self, inputs: Fingerprint) -> Freshness {
        match Stamp::read(&self.stamp) {
            None => Freshness::NoStamp,
            Some(stamp) if stamp.inputs != inputs => Freshness::InputsChanged,
            Some(stamp) if stamp.output != self.output() => Freshness::OutputChanged,
            Some(_) => Freshness::Fresh,
        }
    }

    /// Run `step` unless `freshness` says the last run stands, then stamp it.
    /// `inputs` must be hashed before the step runs: an edit made while it
    /// runs must not be stamped as built.
    pub(crate) fn run(&self, freshness: Freshness, inputs: Fingerprint, step: impl FnOnce()) {
        let why = match freshness {
            Freshness::Fresh => {
                eprintln!("{}: skipped, unchanged since its last run", self.what);
                return;
            }
            Freshness::NoStamp => "no stamp (first build, or node_modules is new)",
            Freshness::InputsChanged => "inputs changed",
            Freshness::OutputChanged => "output changed",
        };
        eprintln!("{}: running, {why}", self.what);
        // Forget the last run first: if this one fails partway, what it
        // leaves behind must not pass for fresh.
        if let Err(e) = std::fs::remove_file(&self.stamp)
            && e.kind() != ErrorKind::NotFound
        {
            panic!("remove {}: {e}", self.stamp.display());
        }
        step();
        if let Some(dir) = self.stamp.parent() {
            std::fs::create_dir_all(dir)
                .unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        }
        Stamp {
            inputs,
            output: self.output(),
        }
        .write(&self.stamp);
    }

    /// By contents: the question is whether it still holds what the step
    /// produced, not when it was written.
    fn output(&self) -> Fingerprint {
        Fnv::new("")
            .paths(self.root, self.output, Change::Contents)
            .finish()
    }
}

impl Stamp {
    /// `None` for a missing or unreadable stamp: both just mean "run it".
    fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let (inputs, output) = text.trim().split_once(' ')?;
        Some(Stamp {
            inputs: Fingerprint(u64::from_str_radix(inputs, 16).ok()?),
            output: Fingerprint(u64::from_str_radix(output, 16).ok()?),
        })
    }

    fn write(&self, path: &Path) {
        let text = format!("{:016x} {:016x}\n", self.inputs.0, self.output.0);
        std::fs::write(path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
}

/// A content hash that a later build can compare against. Hand-rolled
/// FNV-1a 64 because std's `DefaultHasher` may change between Rust
/// releases, and a stamp outlives the toolchain that wrote it. Not
/// cryptographic: it only has to notice edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint(u64);

/// What counts as a change to a hashed file.
#[derive(Clone, Copy)]
pub(crate) enum Change {
    /// Different bytes. (A size change always is one: contents are hashed
    /// length-prefixed.)
    Contents,
    /// Different bytes or mtime: a `touch` counts, as it does for cargo.
    ContentsOrMtime,
}

/// Builds a [`Fingerprint`]: a salt, then files by relative path and
/// contents, walking directories in sorted order. Symlinks are followed, as
/// vite follows them.
pub(crate) struct Fnv(u64);

impl Fnv {
    pub(crate) fn new(salt: &str) -> Self {
        let mut fnv = Fnv(0xcbf2_9ce4_8422_2325);
        fnv.field(salt.as_bytes());
        fnv
    }

    /// Hash each of `paths`, relative to `root`.
    pub(crate) fn paths(mut self, root: &Path, paths: &[&str], change: Change) -> Self {
        for rel in paths {
            self.path(root, Path::new(rel), change);
        }
        self
    }

    pub(crate) fn finish(self) -> Fingerprint {
        Fingerprint(self.0)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// Length-prefixed, so a byte can't move across a boundary unnoticed:
    /// ("ab", "c") and ("a", "bc") hash differently.
    fn field(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
    }

    fn path(&mut self, root: &Path, rel: &Path, change: Change) {
        let full = root.join(rel);
        self.field(rel.as_os_str().as_encoded_bytes());
        if full.is_dir() {
            self.write(b"d");
            let mut names: Vec<_> = std::fs::read_dir(&full)
                .and_then(|dir| dir.map(|entry| entry.map(|e| e.file_name())).collect())
                .unwrap_or_else(|e| panic!("read {}: {e}", full.display()));
            // read_dir's order is the filesystem's whim.
            names.sort();
            for name in names {
                self.path(root, &rel.join(name), change);
            }
            return;
        }
        match std::fs::read(&full) {
            Ok(contents) => {
                self.write(b"f");
                self.field(&without_volatile(rel, contents));
                match change {
                    Change::Contents => {}
                    Change::ContentsOrMtime => self.write(&mtime_nanos(&full).to_le_bytes()),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => self.write(b"-"),
            Err(e) => panic!("read {}: {e}", full.display()),
        }
    }
}

/// Fields of an install record that say when, not what: pnpm rewrites
/// `prunedAt` whenever it prunes, whatever ends up installed. Lines naming
/// one are left out of the record's hash, so a no-op reinstall can't pass
/// for a new install (and rerun vite after it).
const VOLATILE_FIELDS: &[(&str, &str)] = &[("node_modules/.modules.yaml", "prunedAt")];

/// `contents` of the file at `rel`, less the lines naming one of its
/// [`VOLATILE_FIELDS`]: `"prunedAt": "…",` as pnpm writes it (JSON), or
/// `prunedAt: …` (YAML).
pub(crate) fn without_volatile(rel: &Path, contents: Vec<u8>) -> Vec<u8> {
    let fields: Vec<&str> = VOLATILE_FIELDS
        .iter()
        .filter(|(file, _)| Path::new(file) == rel)
        .map(|(_, field)| *field)
        .collect();
    if fields.is_empty() {
        return contents;
    }
    let names = |line: &[u8], field: &str| {
        let line = line.trim_ascii_start();
        let line = line.strip_prefix(b"\"").unwrap_or(line);
        line.strip_prefix(field.as_bytes())
            .is_some_and(|rest| rest.starts_with(b"\"") || rest.starts_with(b":"))
    };
    contents
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| !fields.iter().any(|f| names(line, f)))
        .flatten()
        .copied()
        .collect()
}

/// `path`'s mtime in nanoseconds since the epoch; 0 where the platform
/// can't say, which only makes `touch` invisible there.
fn mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// The checkout's version, or `None` when there is no checkout to read.
/// Never panics: a missing version is a degraded build, not a broken one.
pub(crate) fn git_version(manifest: &Path) -> Option<String> {
    // The toplevel has to *be* the manifest dir, or a source tree unpacked
    // inside some unrelated repository would get that repository's sha.
    let toplevel = git(manifest, &["rev-parse", "--show-toplevel"])?;
    if Path::new(&toplevel).canonicalize().ok()? != manifest.canonicalize().ok()? {
        return None;
    }

    // HEAD may not exist yet in a fresh repository.
    let sha = git(manifest, &["rev-parse", "--short=7", "HEAD"])?;
    // The committer date, not today's: two builds of one sha agree.
    let date = git(manifest, &["log", "-1", "--format=%cs"])?;
    if sha.is_empty() || date.is_empty() {
        return None;
    }
    // Tracked changes only — untracked files are usually build output.
    let dirty = git(manifest, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|out| !out.is_empty());

    if dirty {
        Some(format!("{date}-{sha}-dirty"))
    } else {
        Some(format!("{date}-{sha}"))
    }
}

/// What git itself calls its local environment (`git rev-parse
/// --local-env-vars`): the variables that say which repository a command is
/// in. A git hook exports them, and a build run from one would otherwise ask
/// the hook's repository about `dir`, whatever `-C` says.
const LOCAL_ENV_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// `git -C dir args…`'s output, trimmed; `None` if it can't run or fails.
/// Every git this build runs goes through here, so none of them inherits a
/// hook's repository ([`LOCAL_ENV_VARS`]).
pub(crate) fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    for var in LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    let out = cmd.arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}
