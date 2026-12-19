//! Prepare the embedded site for `rust-embed`, and stamp the build version.
//!
//! By default this runs the Svelte build in `www/` — the dependency install,
//! then `pnpm run build` (or npm's equivalents) — so a plain `cargo build`
//! produces the whole app. vite writes `www/build`, as it would by hand; this
//! script then **copies** that to `$OUT_DIR/site` and gzips the copy (sppl
//! prefers the `.gz`). It never gzips `www/build` in place: that would leave
//! `vite preview` serving `.gz` files, and would race anyone rebuilding the
//! site while cargo runs.
//!
//! This script reruns for reasons that have nothing to do with the site —
//! every `git add` or commit, for the version stamp — so each step of the
//! Svelte build is skipped while its last run still stands. A step leaves a
//! stamp holding content hashes of what it ran on and what it left behind,
//! and runs again only when either no longer matches:
//!
//! - **install** (`pnpm install --frozen-lockfile`, or `npm ci`) on the contents of
//!   the manifests and lockfiles in [`DEP_INPUTS`]. Frozen, because a `cargo
//!   build` must never rewrite the lockfile: a lock that no longer satisfies
//!   `package.json` fails the build instead.
//! - **vite** on those plus [`SOURCE_INPUTS`] — contents *and* mtimes, so a
//!   `touch` of a source reruns vite just as it reruns this script — and on
//!   what is installed. Its output is `www/build`, so a manual `pnpm run
//!   build` of other sources in between is rebuilt rather than embedded as
//!   ours.
//!
//! The stamps live in `www/node_modules/.cache/nems` ([`STAMP_DIR`]), beside
//! what they describe, rather than in `$OUT_DIR`: `www/build` is one
//! directory shared by every profile and target dir (debug, release, an
//! editor's), and vite never writes it the same way twice (SvelteKit stamps
//! each build's time into it). Stamps per profile would each see the other
//! profile's vite run as "output changed" and rebuild, back and forth
//! forever; shared, a `--release` after a debug build finds the site built.
//! `node_modules/.cache` is where JS tools keep such things; it goes with
//! `node_modules`, which is exactly when the stamps must go too.
//!
//! The stamps themselves (and [`Mode`], and the git version) are in
//! `src/build_stamps.rs`, where `tests/build_stamps.rs` can test them.
//!
//! A rerun that touched no site input (a `git add`, a build.rs edit) costs
//! hashing a few hundred KB, not a vite build. (It does recompile the crate:
//! cargo rebuilds whatever depends on a build script that ran, even when
//! what it printed is unchanged.) What each step decided goes to stderr,
//! which `cargo build -vv` shows.
//!
//! Set `NEMS_SKIP_SITE_BUILD=1` (or `true`, `yes`) to skip the Svelte
//! build — for fast backend-only iteration, or when the site is built
//! separately. Whatever is in `www/build` is embedded, and a later build of
//! it (`pnpm run build`) is picked up by the next `cargo build`; if nothing
//! is there, a placeholder page is. `0`, `false`, `no` or empty mean build.
//!
//! Before any of that, [`write_api_types`] writes `www/src/lib/api.gen.ts`,
//! the TypeScript of the web contract, from the types in `src/model.rs`
//! (compiled into this script as [`model`]). It is a site source like any
//! other from then on, so a contract change reruns vite; it is never
//! committed.
//!
//! The second job is `NEMS_VERSION`, the build the binary reports
//! (`nems --version`, `GET /api/version`): the env var when set, else read
//! from the git checkout, else `unknown`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The web contract's types, the same file the crate compiles. Only here do
/// they derive `ts_rs::TS` (see its module docs); most of the rest of it is
/// unused here.
#[allow(dead_code)]
#[path = "src/model.rs"]
mod model;

/// The stamps, [`Mode`] and the git version: the decisions here that can
/// be wrong without failing the build, in a file of their own so that
/// `tests/build_stamps.rs` can test them (see its module docs).
#[path = "src/build_stamps.rs"]
mod build_stamps;

use build_stamps::{Change, Fingerprint, Fnv, Mode, Step, git, git_version};

/// What is embedded when the site isn't built. CI's smoke test looks for
/// "<name> site not built" in what a running image serves, so the text
/// after the name stays as it is.
const PLACEHOLDER: &str = concat!(
    "<!doctype html>\n<html lang=\"en\">\n  <head><meta charset=\"utf-8\" /><title>",
    env!("CARGO_PKG_NAME"),
    "</title></head>\n  <body><p>",
    env!("CARGO_PKG_NAME"),
    " site not built — run <code>pnpm run build</code> in ./www, then rebuild.</p></body>\n</html>\n"
);

/// What the dependency install reads, relative to `www/`. Absent files are
/// hashed as absent, so adding or deleting one is a change too.
const DEP_INPUTS: &[&str] = &[
    "package.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "package-lock.json",
    ".npmrc",
];

/// The rest of what vite reads from the source tree (svelte's config is
/// inline in vite.config.ts). These and [`DEP_INPUTS`] are both what cargo
/// watches and what the vite stamp hashes, so the two can't drift apart.
/// node_modules, .svelte-kit and build are left out: the build writes them.
const SOURCE_INPUTS: &[&str] = &["src", "static", "vite.config.ts", "tsconfig.json"];

/// The package managers' own records of what they installed. They stand in
/// for node_modules (far too big to hash): an install made outside cargo
/// rewrites them, so it can't pass for the one stamped here. Not watched by
/// cargo, since our own install writes them.
const INSTALL_RECORDS: &[&str] = &[
    "node_modules/.modules.yaml",
    "node_modules/.package-lock.json",
];

/// Where the step stamps live, relative to `www/` (see the module docs).
const STAMP_DIR: &str = concat!("node_modules/.cache/", env!("CARGO_PKG_NAME"));

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let site_dir = manifest.join("www");
    let build_dir = site_dir.join("build");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let out_site = out_dir.join("site");

    println!("cargo:rerun-if-env-changed=NEMS_SKIP_SITE_BUILD");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/model.rs");
    println!("cargo:rerun-if-changed=src/build_stamps.rs");
    // What src/model.rs reads to know it is the crate's copy, not ours.
    println!("cargo:rustc-cfg=app_crate");

    write_api_types(&site_dir);

    let mode = Mode::from_env();

    // Rerun when the site source changes. Only paths that exist are
    // emitted: cargo treats a missing one as always-changed, which would
    // rerun this script — and so recompile nems — on every `cargo build`.
    if site_dir.exists() {
        for sub in [DEP_INPUTS, SOURCE_INPUTS].concat() {
            let p = site_dir.join(sub);
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    } else {
        // No site at all (a source tree without `www/`, as a container
        // build may copy): rerun on every build until one appears. That
        // recompiles each time, which costs nothing in a one-shot build.
        println!("cargo:rerun-if-changed={}", site_dir.display());
    }

    match mode {
        Mode::Build if site_dir.join("package.json").exists() => build_site(&site_dir),
        Mode::Build => println!(
            "cargo:warning=no www/package.json; embedding {}",
            if has_site(&build_dir) {
                "the existing www/build"
            } else {
                "a placeholder"
            }
        ),
        // We aren't the ones producing www/build in this mode, so pick up
        // whatever someone else built. (Not in build mode: our own output
        // would retrigger us on every build.)
        Mode::Skip if build_dir.exists() => {
            println!("cargo:rerun-if-changed={}", build_dir.display());
        }
        // Nothing built yet: watching the missing www/build would rerun on
        // every build. www/ itself exists (cargo scans a directory's whole
        // tree), and gains an entry when a `pnpm run build` creates build/;
        // that rerun switches to watching build/ as above.
        Mode::Skip if site_dir.exists() => {
            println!("cargo:rerun-if-changed={}", site_dir.display());
        }
        // Already watched, as missing, above.
        Mode::Skip => {}
    }

    stage_site(&build_dir, &out_site, mode);
    sppl::build::gzip_assets(&out_site).expect("gzip_assets failed");

    stamp_version(&manifest);
}

/// Where [`write_api_types`] writes, relative to `www/`.
const API_TYPES: &str = "src/lib/api.gen.ts";

/// Write [`API_TYPES`] from the types in [`model`]. Only when it would
/// change: it is under `www/src`, where a touch reruns vite. Without a
/// `www/src/lib` to write into (a container stage with only the Rust
/// source) there is no site to type, and nothing is written.
fn write_api_types(site_dir: &Path) {
    let path = site_dir.join(API_TYPES);
    if !path.parent().is_some_and(Path::is_dir) {
        return;
    }
    let want = api_types();
    if std::fs::read_to_string(&path).is_ok_and(|have| have == want) {
        return;
    }
    std::fs::write(&path, want).unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    // As old as what it was made from. Left at "now", it would be a watched
    // file newer than this run, and cargo would run us (and recompile the
    // crate) once more on the next build, to find nothing to do.
    let made_from = std::fs::metadata("src/model.rs").and_then(|m| m.modified());
    if let Ok(when) = made_from {
        let _ = std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(when));
    }
    eprintln!("api types: wrote {}", path.display());
}

/// One exported TypeScript declaration.
struct Decl {
    name: String,
    text: String,
    /// The other declarations it mentions, by name.
    deps: Vec<String>,
}

fn api_types() -> String {
    use ts_rs::{Config, TS};

    fn decl<T: TS + 'static>(cfg: &Config) -> Decl {
        Decl {
            name: T::ident(cfg),
            text: format!("{}export {}\n", T::docs().unwrap_or_default(), T::decl(cfg)),
            deps: T::dependencies(cfg)
                .into_iter()
                .map(|d| d.ts_name)
                .collect(),
        }
    }

    // u64 and i64 are JSON numbers here (milliseconds, bytes, row ids):
    // nothing gets near 2^53, and serde_json doesn't write bigints.
    let cfg = Config::new().with_large_int("number");
    macro_rules! decls {
        ($($t:ident),* $(,)?) => { vec![$(decl::<model::$t>(&cfg)),*] };
    }
    // Every type of the contract, in the order of model.rs. A new one goes
    // here; one that a listed type mentions and this list doesn't fails the
    // build, below.
    let decls = decls![
        ServerId,
        ObjectId,
        Host,
        Volume,
        Snapshot,
        Connection,
        DeviceInfo,
        Transport,
        PlayerState,
        Source,
        Quality,
        QueueInfo,
        MediaServer,
        ServerOrigin,
        LibraryInfo,
        ServerInfo,
        LibraryStats,
        UploadResult,
        AddedAlbum,
        Skipped,
        SkipReason,
        Conflict,
        ImportStatus,
        ImportedZip,
        ImportedAlbum,
        PlaylistId,
        EntryId,
        PlaylistName,
        PlaylistList,
        PlaylistSummary,
        Playlist,
        PlaylistEntry,
        NewPlaylist,
        RenamePlaylist,
        AddEntries,
        EntryOrder,
        BrowseEntry,
        UpnpClass,
        Preset,
        Command,
        CmdRequest,
        PlayRequest,
        DeviceRequest,
        BrowseQuery,
        ArtQuery,
        UploadQuery,
        VersionInfo,
        ErrorBody,
        SleevenoteStatus,
        SleevenotePaired,
        SleevenoteDiscovered,
        SleevenoteSyncState,
        SleevenoteProgress,
        SleevenoteSummary,
        SleevenotePairRequest,
        SleevenoteSyncRequest,
    ];
    for d in &decls {
        for dep in &d.deps {
            assert!(
                decls.iter().any(|other| &other.name == dep),
                "{} mentions {dep}, which api_types() in build.rs doesn't list",
                d.name
            );
        }
    }

    let mut out = String::from(
        "// Generated from src/model.rs by build.rs, on every cargo build: do not edit.\n",
    );
    for d in &decls {
        out.push('\n');
        // ts-rs leaves spaces at the ends of lines.
        for line in d.text.lines() {
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out
}

/// Install the site's dependencies and run vite, each only if stale. pnpm
/// or npm is needed only for a step that has to run: with both stamps
/// standing, a box without either still builds.
fn build_site(site_dir: &Path) {
    let stamps = site_dir.join(STAMP_DIR);
    let tool = match pick_tool() {
        Some(tool) => tool,
        // Whichever tool stamped them: it's the one that would rerun.
        None if Tool::ALL.into_iter().any(|kind| {
            install_step(site_dir, &stamps)
                .freshness(install_inputs(kind, site_dir))
                .is_fresh()
                && vite_step(site_dir, &stamps)
                    .freshness(vite_inputs(kind, site_dir))
                    .is_fresh()
        }) =>
        {
            eprintln!("install, vite: skipped, unchanged since their last run (no pnpm or npm)");
            return;
        }
        None => panic!(
            "no pnpm or npm on PATH, and the site needs building — install one, or set \
             NEMS_SKIP_SITE_BUILD=1 to skip it"
        ),
    };

    let install = install_step(site_dir, &stamps);
    let inputs = install_inputs(tool.kind, site_dir);
    // The stamp lives in node_modules: no node_modules, no stamp, so a
    // deleted one always reinstalls.
    install.run(install.freshness(inputs), inputs, || {
        let (args, lock) = tool.kind.install(site_dir);
        match lock {
            Lock::Pinned => {}
            Lock::Unpinned => println!(
                "cargo:warning=npm can't read www/pnpm-lock.yaml and there is no \
                 package-lock.json: the site's dependencies were installed unpinned \
                 (`npm install --no-package-lock`). Install pnpm for the locked versions."
            ),
        }
        run(&tool.cmd, args, site_dir, "dependency install");
    });

    let vite = vite_step(site_dir, &stamps);
    // Hashed after the install: it rewrites the records it reads.
    let inputs = vite_inputs(tool.kind, site_dir);
    vite.run(vite.freshness(inputs), inputs, || {
        run(&tool.cmd, tool.kind.build_args(), site_dir, "svelte build");
        let build_dir = site_dir.join("build");
        if !has_site(&build_dir) {
            panic!(
                "svelte build produced no output at {} — check the build, or set \
                 NEMS_SKIP_SITE_BUILD=1 to skip",
                build_dir.display()
            );
        }
    });
}

fn install_step<'a>(site_dir: &'a Path, stamps: &Path) -> Step<'a> {
    Step {
        what: "install",
        stamp: stamps.join("install.stamp"),
        root: site_dir,
        output: INSTALL_RECORDS,
    }
}

fn vite_step<'a>(site_dir: &'a Path, stamps: &Path) -> Step<'a> {
    Step {
        what: "vite",
        stamp: stamps.join("vite.stamp"),
        root: site_dir,
        output: &["build"],
    }
}

/// How a step runs is one of its inputs: a new tool or flag reruns it.
/// Contents only: what gets installed depends on nothing else, and a
/// touched package.json shouldn't cost npm users a full `npm ci` (vite
/// still reruns on the touch).
fn install_inputs(kind: Tool, site_dir: &Path) -> Fingerprint {
    Fnv::new(&kind.command_line(kind.install(site_dir).0))
        .paths(site_dir, DEP_INPUTS, Change::Contents)
        .finish()
}

/// The install records by contents only (less
/// `build_stamps::VOLATILE_FIELDS`): a frozen reinstall leaves them as
/// they were, and installs the same packages.
fn vite_inputs(kind: Tool, site_dir: &Path) -> Fingerprint {
    Fnv::new(&kind.command_line(kind.build_args()))
        .paths(
            site_dir,
            &[DEP_INPUTS, SOURCE_INPUTS].concat(),
            Change::ContentsOrMtime,
        )
        .paths(site_dir, INSTALL_RECORDS, Change::Contents)
        .finish()
}

/// Fill `out` with a fresh copy of `build_dir`, or the placeholder.
fn stage_site(build_dir: &Path, out: &Path, mode: Mode) {
    if out.exists() {
        std::fs::remove_dir_all(out).expect("clear $OUT_DIR/site");
    }
    std::fs::create_dir_all(out).expect("create $OUT_DIR/site");
    if has_site(build_dir) {
        copy_dir(build_dir, out).expect("copy www/build into $OUT_DIR/site");
        return;
    }
    std::fs::write(out.join("index.html"), PLACEHOLDER).expect("write placeholder");
    match mode {
        Mode::Skip => println!(
            "cargo:warning=NEMS_SKIP_SITE_BUILD set and no www/build found; \
             embedding a placeholder."
        ),
        // Only reachable without a www/package.json, already warned about:
        // a vite build that produces nothing panics.
        Mode::Build => {}
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            std::fs::create_dir_all(&target)?;
            copy_dir(&entry.path(), &target)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Stamp the build this binary came from into `NEMS_VERSION`, as
/// `YYYY-MM-DD-<sha7>`. The environment wins (a build without `.git` has
/// nothing else); a checkout falls back to git; anything else is honestly
/// `unknown` rather than a guess.
fn stamp_version(manifest: &Path) {
    println!("cargo:rerun-if-env-changed=NEMS_VERSION");
    let version = match std::env::var("NEMS_VERSION") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => match git_version(manifest) {
            // Only a checkout has a HEAD to watch.
            Some(version) => {
                rerun_on_head(manifest);
                version
            }
            None => {
                println!(
                    "cargo:warning=no NEMS_VERSION and no git checkout at {}; the build \
                     version is \"unknown\". Pass NEMS_VERSION=<YYYY-MM-DD-sha7> when \
                     building outside a checkout.",
                    manifest.display()
                );
                "unknown".to_string()
            }
        },
    };
    println!("cargo:rustc-env=NEMS_VERSION={version}");
}

/// Re-run this script when HEAD moves, so a new commit re-stamps the
/// version. Only existing paths are emitted (see the note in `main`).
/// Watching the index reruns the whole script on every `git add`; the site
/// stamps are what keep that from costing a vite build.
///
/// The known gap: `-dirty` is decided when this script runs, so an unstaged
/// edit made afterwards shows up only after the next commit/add/checkout.
fn rerun_on_head(manifest: &Path) {
    let mut paths = vec![
        git(manifest, &["rev-parse", "--git-path", "HEAD"]),
        git(manifest, &["rev-parse", "--git-path", "index"]),
        git(manifest, &["rev-parse", "--git-path", "packed-refs"]),
    ];
    // Committing on a branch moves its ref file, not HEAD.
    if let Some(head_ref) = git(manifest, &["symbolic-ref", "-q", "HEAD"]) {
        paths.push(git(manifest, &["rev-parse", "--git-path", &head_ref]));
    }
    for path in paths.into_iter().flatten() {
        // `--git-path` may answer relative to the cwd, which is `-C manifest`.
        let path = manifest.join(path);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

/// Does `build_dir` contain a usable site?
fn has_site(build_dir: &Path) -> bool {
    build_dir.join("index.html").exists() || build_dir.join("index.html.gz").exists()
}

fn run(cmd: &Path, args: &[&str], dir: &Path, what: &str) {
    eprintln!("+ {} {}", cmd.display(), args.join(" "));
    let status = Command::new(cmd)
        .args(args)
        .current_dir(dir)
        // Our stdout is cargo's directive channel; a tool printing a line
        // that starts with `cargo:` would be obeyed.
        .stdout(std::io::stderr())
        .status()
        .unwrap_or_else(|e| panic!("failed to spawn `{}`: {e}", cmd.display()));
    if !status.success() {
        panic!(
            "{what} (`{} {}`) failed with status {status}",
            cmd.display(),
            args.join(" ")
        );
    }
}

#[derive(Clone, Copy)]
enum Tool {
    Pnpm,
    Npm,
}

/// Whether an install holds to a lockfile.
#[derive(Clone, Copy)]
enum Lock {
    Pinned,
    /// npm, with only pnpm's lockfile (or none) to go on.
    Unpinned,
}

impl Tool {
    const ALL: [Tool; 2] = [Tool::Pnpm, Tool::Npm];

    fn name(self) -> &'static str {
        match self {
            Tool::Pnpm => "pnpm",
            Tool::Npm => "npm",
        }
    }

    /// Install exactly what the lockfile pins, and never rewrite it.
    fn install(self, site_dir: &Path) -> (&'static [&'static str], Lock) {
        match self {
            Tool::Pnpm => (&["install", "--frozen-lockfile"], Lock::Pinned),
            Tool::Npm if site_dir.join("package-lock.json").exists() => (&["ci"], Lock::Pinned),
            // npm can't read pnpm-lock.yaml, so there is nothing to hold it to;
            // at least don't write a lockfile into the source tree.
            Tool::Npm => (&["install", "--no-package-lock"], Lock::Unpinned),
        }
    }

    fn build_args(self) -> &'static [&'static str] {
        match self {
            Tool::Pnpm | Tool::Npm => &["run", "build"],
        }
    }

    fn command_line(self, args: &[&str]) -> String {
        format!("{} {}", self.name(), args.join(" "))
    }
}

struct Found {
    kind: Tool,
    cmd: PathBuf,
}

/// pnpm preferred, npm as the fallback.
fn pick_tool() -> Option<Found> {
    Tool::ALL
        .into_iter()
        .find_map(|kind| which(kind.name()).map(|cmd| Found { kind, cmd }))
}

fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(cmd))
        .find(|candidate| candidate.is_file())
}
