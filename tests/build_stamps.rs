//! The decisions `build.rs` makes that can be wrong without failing the
//! build, from `src/build_stamps.rs`: the `NEMS_SKIP_SITE_BUILD` words, the
//! site steps' stamps and the hashes under them, and the guard that keeps a
//! source tree inside someone else's repository from stamping their sha.
//! Cargo never runs a build script's own tests, so the file is included here
//! just as `build.rs` includes it.
//!
//! Scratch dirs under the system temp dir only. The git tests make their own
//! repositories there, with git deaf to the user's config and hooks, and
//! fixed dates, so a commit's sha and day are the same on every machine.

// `build.rs`'s half of it (`Mode::from_env`, `Freshness::is_fresh`) is
// unused here.
#[allow(dead_code)]
#[path = "../src/build_stamps.rs"]
mod build_stamps;

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use build_stamps::{
    BadMode, Change, Fingerprint, Fnv, Freshness, Mode, Step, git_version, without_volatile,
};

/// A fresh directory under the system temp dir, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nems-stamps-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Left over from an earlier run that died, under a pid since reused.
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Set `path`'s mtime to `secs` after the epoch, rather than wait for the
/// clock to move.
fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(secs)))
        .unwrap_or_else(|e| panic!("set the mtime of {}: {e}", path.display()));
}

/// A step whose output is `build/`, as vite's is, stamped where `build.rs`
/// keeps its stamps.
fn step(root: &Path) -> Step<'_> {
    Step {
        what: "test step",
        stamp: root.join("node_modules/.cache/nems/test.stamp"),
        root,
        output: &["build"],
    }
}

/// What a run of [`step`] leaves behind.
fn build(root: &Path, page: &str) {
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(root.join("build/index.html"), page).unwrap();
}

/// Some inputs, told apart by name. What they hash is beside the point
/// here; that a stamp remembers which ones it ran on is not.
fn inputs(name: &str) -> Fingerprint {
    Fnv::new(name).finish()
}

#[test]
fn a_step_without_a_stamp_runs_once_and_then_stands() {
    let site = Scratch::new("no-stamp");
    let step = step(&site.0);
    let ran = inputs("v1");
    assert_eq!(step.freshness(ran), Freshness::NoStamp);
    // A stamp that can't be read is as good as none.
    fs::create_dir_all(step.stamp.parent().unwrap()).unwrap();
    fs::write(&step.stamp, "not a stamp\n").unwrap();
    assert_eq!(step.freshness(ran), Freshness::NoStamp);

    let runs = Cell::new(0);
    let run = || {
        runs.set(runs.get() + 1);
        build(&site.0, "<p>v1</p>");
    };
    step.run(step.freshness(ran), ran, run);
    assert_eq!(runs.get(), 1);
    assert_eq!(step.freshness(ran), Freshness::Fresh);
    step.run(step.freshness(ran), ran, run);
    assert_eq!(runs.get(), 1, "a step whose last run stands ran again");
}

#[test]
fn changed_inputs_rerun_a_step_and_the_new_stamp_holds_them() {
    let site = Scratch::new("inputs");
    let step = step(&site.0);
    let (old, new) = (inputs("v1"), inputs("v2"));
    step.run(step.freshness(old), old, || build(&site.0, "<p>v1</p>"));
    assert_eq!(step.freshness(new), Freshness::InputsChanged);

    step.run(step.freshness(new), new, || build(&site.0, "<p>v2</p>"));
    assert_eq!(step.freshness(new), Freshness::Fresh);
    // Going back is a change too: a stamp holds the last run only.
    assert_eq!(step.freshness(old), Freshness::InputsChanged);
}

#[test]
fn an_output_replaced_or_removed_since_the_run_reruns_the_step() {
    let site = Scratch::new("output");
    let step = step(&site.0);
    let ran = inputs("v1");
    step.run(step.freshness(ran), ran, || build(&site.0, "<p>ours</p>"));

    // A `pnpm run build` by hand of other sources, or another profile's.
    build(&site.0, "<p>theirs</p>");
    assert_eq!(step.freshness(ran), Freshness::OutputChanged);

    // Put back byte for byte, at another time: it holds what the step made,
    // and when it was written is no reason to rebuild it.
    build(&site.0, "<p>ours</p>");
    set_mtime(&site.0.join("build/index.html"), 1_000_000_000);
    assert_eq!(step.freshness(ran), Freshness::Fresh);

    fs::remove_dir_all(site.0.join("build")).unwrap();
    assert_eq!(step.freshness(ran), Freshness::OutputChanged);
}

#[test]
fn a_step_that_fails_partway_leaves_no_stamp_to_pass_for_fresh() {
    let site = Scratch::new("failed");
    let step = step(&site.0);
    let (old, new) = (inputs("v1"), inputs("v2"));
    step.run(step.freshness(old), old, || build(&site.0, "<p>v1</p>"));

    // An install that dies before rewriting its records, the only output it
    // is judged by: what it changed doesn't show in the output's hash.
    let died = std::panic::catch_unwind(AssertUnwindSafe(|| {
        step.run(step.freshness(new), new, || panic!("the install died"));
    }));
    assert!(died.is_err());
    // So with the inputs put back as they were, only the missing stamp
    // keeps the half-done run from passing for the old one.
    assert_eq!(step.freshness(old), Freshness::NoStamp);
    assert_eq!(step.freshness(new), Freshness::NoStamp);
}

#[test]
fn a_touch_changes_the_fingerprint_only_where_mtimes_count() {
    let site = Scratch::new("touch");
    let src = site.0.join("src/app.ts");
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::write(&src, "let a = 1;\n").unwrap();
    let hash = |change: Change| Fnv::new("").paths(&site.0, &["src"], change).finish();

    set_mtime(&src, 1_700_000_000);
    let (contents, or_mtime) = (hash(Change::Contents), hash(Change::ContentsOrMtime));
    set_mtime(&src, 1_700_000_001);
    assert_eq!(
        hash(Change::Contents),
        contents,
        "a touch changed the contents' hash"
    );
    assert_ne!(
        hash(Change::ContentsOrMtime),
        or_mtime,
        "a touch went unnoticed"
    );

    // An edit of the same length, with the old mtime put back: both see it.
    fs::write(&src, "let b = 1;\n").unwrap();
    set_mtime(&src, 1_700_000_000);
    assert_ne!(
        hash(Change::Contents),
        contents,
        "a same-length edit went unnoticed"
    );
    assert_ne!(
        hash(Change::ContentsOrMtime),
        or_mtime,
        "a same-length edit went unnoticed"
    );
}

#[test]
fn an_absent_file_hashes_differently_from_an_empty_one() {
    let site = Scratch::new("absent");
    // Adding or deleting one of these is a change, even with nothing in it.
    let hash = || {
        Fnv::new("")
            .paths(&site.0, &["package-lock.json", "static"], Change::Contents)
            .finish()
    };
    let absent = hash();
    fs::write(site.0.join("package-lock.json"), "").unwrap();
    let empty_file = hash();
    assert_ne!(empty_file, absent, "an empty file hashed as an absent one");
    fs::create_dir(site.0.join("static")).unwrap();
    assert_ne!(
        hash(),
        empty_file,
        "an empty directory hashed as an absent one"
    );
}

/// pnpm's install record, the one with a `prunedAt`.
const MODULES_YAML: &str = "node_modules/.modules.yaml";

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}

#[test]
fn pruned_at_is_left_out_of_pnpms_install_record_as_json_or_yaml() {
    let rel = Path::new(MODULES_YAML);
    // As pnpm writes it today (JSON, which is YAML too).
    let json = "{\n  \"layoutVersion\": 5,\n  \"prunedAt\": \"Sat, 05 Dec 2026 07:18:57 GMT\",\n  \"storeDir\": \"/store/v10\"\n}\n";
    assert_eq!(
        text(without_volatile(rel, json.into())),
        "{\n  \"layoutVersion\": 5,\n  \"storeDir\": \"/store/v10\"\n}\n"
    );
    let yaml = "layoutVersion: 5\nprunedAt: Sat, 05 Dec 2026 07:18:57 GMT\nstoreDir: /store/v10\n";
    assert_eq!(
        text(without_volatile(rel, yaml.into())),
        "layoutVersion: 5\nstoreDir: /store/v10\n"
    );
    // On the last line, with no newline after it.
    assert_eq!(
        text(without_volatile(
            rel,
            "layoutVersion: 5\nprunedAt: today".into()
        )),
        "layoutVersion: 5\n"
    );

    // So a reinstall that only pruned hashes as the install it repeats, and
    // vite doesn't rerun after it; any other change to the record still shows.
    let site = Scratch::new("pruned");
    let record = site.0.join(MODULES_YAML);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    let hash = || {
        Fnv::new("")
            .paths(&site.0, &[MODULES_YAML], Change::Contents)
            .finish()
    };
    fs::write(&record, json).unwrap();
    let installed = hash();
    fs::write(&record, json.replace("Sat, 05 Dec", "Sun, 06 Dec")).unwrap();
    assert_eq!(hash(), installed, "a new prunedAt passed for a new install");
    fs::write(&record, json.replace("/store/v10", "/store/v11")).unwrap();
    assert_ne!(hash(), installed, "a changed install record went unnoticed");
}

#[test]
fn a_look_alike_key_or_another_files_pruned_at_is_kept() {
    let rel = Path::new(MODULES_YAML);
    let look_alikes =
        "prunedAtLeast: never\n  \"prunedAtLeast\": \"never\",\nnotPrunedAt: x\nnote: prunedAt\n";
    assert_eq!(text(without_volatile(rel, look_alikes.into())), look_alikes);

    // Only pnpm's record is known to say when rather than what: npm's, a
    // manifest, or a .modules.yaml somewhere else keep every line.
    let yaml = "layoutVersion: 5\nprunedAt: Sat, 05 Dec 2026 07:18:57 GMT\n";
    for other in [
        "node_modules/.package-lock.json",
        "package.json",
        ".modules.yaml",
        "node_modules/some-dep/.modules.yaml",
    ] {
        assert_eq!(
            text(without_volatile(Path::new(other), yaml.into())),
            yaml,
            "{other}"
        );
    }
}

#[test]
fn skip_site_build_takes_clap_boolish_words_in_any_case() {
    assert_eq!(Mode::parse(None), Ok(Mode::Build), "unset");
    let table = [
        (
            ["", "0", "false", "f", "no", "n", "off"].as_slice(),
            Mode::Build,
        ),
        (["1", "true", "t", "yes", "y", "on"].as_slice(), Mode::Skip),
    ];
    for (words, mode) in table {
        for word in words {
            for raw in [word.to_string(), word.to_uppercase(), format!(" {word}\n")] {
                assert_eq!(Mode::parse(Some(OsStr::new(&raw))), Ok(mode), "{raw:?}");
            }
        }
    }
}

#[test]
fn skip_site_build_refuses_any_other_value_by_name() {
    for raw in ["2", "maybe", "skip", "yes please", "-1"] {
        let refused = Mode::parse(Some(OsStr::new(raw)));
        assert_eq!(refused, Err(BadMode::Unknown(raw.to_string())));
        // What `build.rs` panics with: it names the variable and the value.
        let message = refused.unwrap_err().to_string();
        assert!(
            message.starts_with(&format!("NEMS_SKIP_SITE_BUILD={raw:?}: set it to 1")),
            "{message}"
        );
    }
    assert_eq!(
        Mode::parse(Some(OsStr::new(" Maybe "))),
        Err(BadMode::Unknown("maybe".to_string())),
        "shown as it was compared, trimmed and lowercased"
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"y\xffs");
        assert_eq!(
            Mode::parse(Some(raw)),
            Err(BadMode::NotUnicode(raw.to_owned()))
        );
    }
}

/// What would point git at another repository than the one its `-C` dir is
/// in. A git hook sets some of them.
const REPOSITORY_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// The committer's date (2024-01-02T03:04:05Z) and the author's
/// (2020-05-06T07:08:09Z), different so that a version can only show the
/// right one.
const COMMITTER_DATE: &str = "1704164645 +0000";
const AUTHOR_DATE: &str = "1588748889 +0000";

/// `git -C dir args…` for a test's own setup: no user or system config, no
/// hooks, no repository named by the environment, and fixed dates.
fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=nems tests",
            "-c",
            "user.email=tests@nems.invalid",
        ])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // Never look above the scratch dirs for a repository.
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .env("GIT_COMMITTER_DATE", COMMITTER_DATE)
        .env("GIT_AUTHOR_DATE", AUTHOR_DATE)
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT");
    for var in REPOSITORY_ENV {
        cmd.env_remove(var);
    }
    let out = cmd.output().expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository at `dir` with one commit, of `a.txt`.
fn repo(dir: &Path) {
    repo_of(dir, "one");
}

/// Like [`repo`], with `a.txt` and the commit message being `text`: two
/// repositories made with the same text have the same commit sha, since
/// everything else about a commit is fixed here.
fn repo_of(dir: &Path, text: &str) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    fs::write(dir.join("a.txt"), format!("{text}\n")).unwrap();
    git(dir, &["add", "a.txt"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", text]);
}

#[test]
fn a_directory_inside_someone_elses_repository_has_no_version() {
    let scratch = Scratch::new("nested");
    let theirs = scratch.0.join("theirs");
    repo(&theirs);
    // Our source tree, unpacked inside it.
    let ours = theirs.join("vendor/nems");
    fs::create_dir_all(&ours).unwrap();

    assert!(
        git_version(&theirs).is_some(),
        "their repository has a version"
    );
    assert_eq!(git_version(&ours), None);
}

#[test]
fn a_repository_toplevel_is_versioned_by_its_commit_date_and_short_sha() {
    let scratch = Scratch::new("toplevel");
    repo(&scratch.0);
    let sha = git(&scratch.0, &["rev-parse", "HEAD"]);
    // The committer's day: not the author's, and not today.
    assert_eq!(
        git_version(&scratch.0),
        Some(format!("2024-01-02-{}", &sha[..7]))
    );
}

#[test]
fn a_tracked_edit_marks_the_version_dirty_and_an_untracked_file_does_not() {
    let scratch = Scratch::new("dirty");
    repo(&scratch.0);
    let clean = git_version(&scratch.0).expect("a version");
    assert!(!clean.ends_with("-dirty"), "{clean}");

    // Build output, usually.
    fs::write(scratch.0.join("untracked.txt"), "x\n").unwrap();
    assert_eq!(git_version(&scratch.0).as_ref(), Some(&clean));

    fs::write(scratch.0.join("a.txt"), "one, edited\n").unwrap();
    assert_eq!(git_version(&scratch.0), Some(format!("{clean}-dirty")));
}

#[test]
fn a_repository_without_a_commit_has_no_version() {
    let scratch = Scratch::new("unborn");
    git(&scratch.0, &["init", "-q"]);
    assert_eq!(git_version(&scratch.0), None);
}

#[test]
fn a_staged_edit_marks_the_version_dirty_too() {
    let scratch = Scratch::new("staged");
    repo(&scratch.0);
    let clean = git_version(&scratch.0).expect("a version");
    fs::write(scratch.0.join("a.txt"), "one, staged\n").unwrap();
    git(&scratch.0, &["add", "a.txt"]);
    assert_eq!(git_version(&scratch.0), Some(format!("{clean}-dirty")));
}

/// Set in the child of [`a_hooks_git_dir_does_not_decide_which_repository_is_versioned`]
/// to the three directories it asks about (plain, ours, theirs), separated by `|`.
const CHILD: &str = "NEMS_STAMPS_TEST_CHILD";

#[test]
fn a_hooks_git_dir_does_not_decide_which_repository_is_versioned() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let scratch = Scratch::new("hook-env");
    // Different commits, or a leak of `theirs` into `ours` could not show.
    let theirs = scratch.0.join("theirs");
    repo_of(&theirs, "theirs");
    // Dirty, so that a leaked work tree or index would show as well.
    fs::write(theirs.join("a.txt"), "theirs, edited\n").unwrap();
    let ours = scratch.0.join("ours");
    repo_of(&ours, "ours");
    assert_ne!(
        git(&ours, &["rev-parse", "HEAD"]),
        git(&theirs, &["rev-parse", "HEAD"]),
        "the two repositories must be told apart by their commits"
    );
    let plain = scratch.0.join("plain");
    fs::create_dir_all(&plain).unwrap();

    // The environment is process-wide and the tests run in parallel, so the
    // hook's variables are given to a child run of this very test binary.
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_hooks_git_dir_does_not_decide_which_repository_is_versioned_in_child",
            "--nocapture",
        ])
        .env(
            CHILD,
            format!(
                "{}|{}|{}",
                plain.display(),
                ours.display(),
                theirs.display()
            ),
        )
        .env("GIT_DIR", theirs.join(".git"))
        .env("GIT_INDEX_FILE", theirs.join(".git/index"))
        .output()
        .expect("run the child");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

/// The child half: it runs with a hook's `GIT_DIR` naming `theirs`.
#[test]
fn a_hooks_git_dir_does_not_decide_which_repository_is_versioned_in_child() {
    let Some(dirs) = std::env::var_os(CHILD) else {
        return;
    };
    let dirs = dirs.into_string().unwrap();
    let [plain, ours, theirs] = dirs.split('|').collect::<Vec<_>>()[..] else {
        panic!("{dirs:?}");
    };
    // Every question is asked before any is judged, so one leak can't hide
    // another: each of these has to be able to fail on its own.
    let plain_version = git_version(Path::new(plain));
    let ours_version = git_version(Path::new(ours));
    let theirs_version = git_version(Path::new(theirs));
    let ours_sha = git(Path::new(ours), &["rev-parse", "HEAD"]);
    let theirs_sha = git(Path::new(theirs), &["rev-parse", "HEAD"]);
    assert_ne!(ours_sha, theirs_sha);

    let mut wrong = Vec::new();
    // Not a repository at all: git must not borrow the one GIT_DIR names.
    if plain_version.is_some() {
        wrong.push(format!("plain directory: {plain_version:?}"));
    }
    // A repository of its own is versioned by its own commit, not theirs.
    if ours_version != Some(format!("2024-01-02-{}", &ours_sha[..7])) {
        wrong.push(format!("ours, clean, with its own sha: {ours_version:?}"));
    }
    if theirs_version != Some(format!("2024-01-02-{}-dirty", &theirs_sha[..7])) {
        wrong.push(format!("theirs, dirty: {theirs_version:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
