//! A warm start (OWL-678; architecture section 8, "A warm start"): the
//! folders a build writes (`stack.warm`, such as `target`) copied,
//! copy-on-write where the file system can, into a worktree that holds no
//! build yet, from the project's
//! slot, which the last gate that passed filled.
//!
//! The slot is `.warm/slot` in the project's run-cache tree
//! ([`crate::run_caches::tree`]), a name no run cache can take, and no
//! sandbox opens it. A seed (`Warm::seed`) copies it into a worktree under
//! the slot's lock taken shared, aging every copied file and folder to no
//! newer than one second before the oldest file git lists there, so a build
//! tool that compares times, as cargo does, builds the project's own code
//! again and keeps only what it built from the dependencies. A replacement
//! (`Warm::publish`) copies a worktree whose gate passed beside the slot, then swaps the copy
//! in under the lock taken alone. A lock not had within [`LOCK_WAIT`] skips
//! either with a warning; neither ever fails a run. The copies go through
//! `owlshift_platform::files::clone_tree`, which follows no link.
//!
//! A gate place (`owlshift gate`'s, a base check's) makes its worktree at
//! the same path for every check, so its build is kept between them
//! (OWL-686): after a check whose isolation held, `Warm::keep` moves the
//! folders to the place's `kept` folder, beside the worktree and outside
//! every sandbox; the next check's `Warm::start` moves them back and ages
//! them as a seed is aged, before any command runs. rustc's incremental
//! cache, which only serves the folder it was built in, then spares most of
//! the compile. The place's own lock, which its check holds throughout,
//! guards `kept`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use owlshift_adapters::forge::Repo;
use owlshift_platform::files::{age_tree, clone_tree, move_tree};

use crate::executor::Git;
use crate::executor::gate::agent_git_args;
use crate::project::{lock_file_shared_within, lock_file_within};

/// The folder of a project's warm start in its run-cache tree.
pub const PLACE: &str = ".warm";
/// The copy seeds are made from, in [`PLACE`].
const SLOT: &str = "slot";
/// The lock of the slot, in [`PLACE`].
const LOCK: &str = "lock";
/// How long a seed or a replacement waits for the slot's lock. A seed holds
/// it shared while it copies, a few seconds; a replacement alone only to
/// swap its copy in, an instant.
pub const LOCK_WAIT: Duration = Duration::from_secs(20);
/// How often that wait tries the lock.
const LOCK_POLL: Duration = Duration::from_millis(50);
/// A copy being made, or one replaced, removed after the swap: the start of
/// their names in [`PLACE`].
const NEXT: &str = "next-";
const TRASH: &str = "trash-";
/// How old a copy being made or replaced must be for another replacement to
/// remove it: a younger one may be another replacement's still under way.
const TRASH_AGE: Duration = Duration::from_secs(3_600);

/// The warm start of one project's runs: where its slot lies and the folders
/// it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warm {
    /// The cache directory, whose parts the runner does not check, and the
    /// project's [`PLACE`] under it; `None` without a cache directory.
    place: Option<(PathBuf, PathBuf)>,
    folders: Vec<String>,
    lock_wait: Duration,
}

impl Default for Warm {
    /// No warm start.
    fn default() -> Self {
        Self {
            place: None,
            folders: Vec::new(),
            lock_wait: LOCK_WAIT,
        }
    }
}

impl Warm {
    /// `folders` (`stack.warm`, as the project file declares them) for
    /// `repo`'s runs, its slot under the cache directory `cache_dir`. Nothing
    /// is made or read: a project that declares none, or a system with no
    /// cache directory, has no warm start.
    pub fn new(cache_dir: Option<&Path>, repo: &Repo, folders: &[String]) -> Self {
        Self {
            place: cache_dir.map(|dir| (dir.to_owned(), place(dir, repo))),
            folders: folders.to_vec(),
            lock_wait: LOCK_WAIT,
        }
    }

    /// The same warm start, waiting `wait` for the slot's lock: a test
    /// bench's.
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// The folders a worktree starts with.
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    /// The project's [`PLACE`], when there is a warm start.
    pub fn place(&self) -> Option<&Path> {
        self.active().map(|(_, place)| place.as_path())
    }

    fn active(&self) -> Option<(&PathBuf, &PathBuf)> {
        let (root, place) = self.place.as_ref()?;
        (!self.folders.is_empty()).then_some((root, place))
    }

    /// [`Warm::start`] with no kept build: a ticket's worktree.
    pub(crate) fn seed(&self, git: &Git, worktree: &Path) -> Vec<String> {
        self.start(git, worktree, None)
    }

    /// Starts `worktree`'s folders, when it holds no path git ignores and
    /// none of the folders, and no submodule: a worktree that held a build
    /// keeps its own. A gate place's build kept in `kept` ([`Warm::keep`],
    /// OWL-686) goes back first, moved, since it was built at this same path;
    /// the folders it does not hold are copied from the slot. Either way
    /// they are aged. What is left of `kept` is then removed, so it exists
    /// only between a place's checks. `git` runs as the agent. Returns the
    /// warnings, one per thing skipped for a reason a person can act on; a
    /// worktree that has its own build, or a slot not filled yet, says
    /// nothing.
    pub(crate) fn start(&self, git: &Git, worktree: &Path, kept: Option<&Path>) -> Vec<String> {
        let warn = |what: String| format!("the warm start {what}: this worktree starts cold");
        let mut warnings = Vec::new();
        let kept = kept.filter(|kept| fs::symlink_metadata(kept).is_ok());
        let slot = self.active().and_then(|(root, place)| {
            let slot = place.join(SLOT);
            match fs::symlink_metadata(&slot) {
                Err(_) => None,
                Ok(meta) if !meta.is_dir() => {
                    warnings.push(warn(format!(
                        "found {} is not a folder (remove it)",
                        slot.display()
                    )));
                    None
                }
                Ok(_) => Some((root, place)),
            }
        });
        if kept.is_none() && slot.is_none() {
            return warnings;
        }
        let floor = match pristine_floor(git, worktree) {
            Ok(Some(floor)) => floor,
            Ok(None) => {
                drop_kept(kept, &mut warnings);
                return warnings;
            }
            Err(why) => {
                warnings.push(warn(format!("could not read the worktree ({why})")));
                drop_kept(kept, &mut warnings);
                return warnings;
            }
        };
        let mut folders = Vec::new();
        for folder in &self.folders {
            if fs::symlink_metadata(worktree.join(folder)).is_ok() {
                continue;
            }
            match ignored(git, worktree, folder) {
                Ok(true) => {}
                Ok(false) => {
                    warnings.push(format!(
                        "the warm start skips {folder}, which git does not ignore here: a copy \
                         there would read as uncommitted"
                    ));
                    continue;
                }
                Err(why) => {
                    warnings.push(format!("the warm start skips {folder}: {why}"));
                    continue;
                }
            }
            if let Some(kept) = kept
                && restore(kept, worktree, folder, floor, &mut warnings)
            {
                continue;
            }
            folders.push(folder);
        }
        drop_kept(kept, &mut warnings);
        let Some((root, place)) = slot else {
            return warnings;
        };
        if folders.is_empty() {
            return warnings;
        }
        if let Err(why) = crate::run_caches::make(root, place) {
            warnings.push(warn(why));
            return warnings;
        }
        let held = lock_file_shared_within(&place.join(LOCK), self.lock_wait, LOCK_POLL);
        let Ok(Some(_held)) = held else {
            warnings.push(warn(self.unlocked(held.err())));
            return warnings;
        };
        for folder in folders {
            let made = clone_tree(
                place,
                &format!("{SLOT}/{folder}"),
                worktree,
                folder,
                Some(floor),
            );
            match made {
                Ok(()) => {}
                Err(error) => {
                    let _ = fs::remove_dir_all(worktree.join(folder));
                    if error.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(format!(
                            "the warm start could not copy {folder} into this worktree, which \
                             builds it cold: {error}"
                        ));
                    }
                }
            }
        }
        warnings
    }

    /// Replaces the slot with a copy of `worktree`'s folders, after a gate
    /// there passed and isolation held; a folder the worktree lacks, or that
    /// git does not ignore there, is carried over from the slot replaced.
    /// `git` runs as the agent. Returns the warnings.
    pub(crate) fn publish(&self, git: &Git, worktree: &Path) -> Vec<String> {
        let Some((root, place)) = self.active() else {
            return Vec::new();
        };
        let (fresh, mut warnings) = self.built(git, worktree, "the warm start keeps no copy of");
        if fresh.is_empty() {
            return warnings;
        }
        if let Err(why) = crate::run_caches::make(root, place) {
            warnings.push(format!("the warm start's copy is not replaced: {why}"));
            return warnings;
        }
        let not_replaced = |why: String| format!("the warm start's copy is not replaced: {why}");
        // The copy is made beside the slot under a name of its own, with no
        // lock: the worktree's run has ended, and no other replacement
        // takes that name.
        let next_name = format!("{NEXT}{}", unique());
        let next = place.join(&next_name);
        for folder in &fresh {
            if let Err(error) = clone_tree(
                worktree,
                folder,
                place,
                &format!("{next_name}/{folder}"),
                None,
            ) {
                warnings.push(not_replaced(format!(
                    "{folder} could not be copied: {error}"
                )));
                remove_all(&[next], &mut warnings);
                return warnings;
            }
        }
        // The declared folders this worktree lacks come from the slot, read
        // as a seed reads it.
        let carried: Vec<&String> = self
            .folders
            .iter()
            .filter(|folder| !fresh.contains(folder))
            .collect();
        if !carried.is_empty() {
            let held = lock_file_shared_within(&place.join(LOCK), self.lock_wait, LOCK_POLL);
            let Ok(Some(_held)) = held else {
                warnings.push(not_replaced(self.unlocked(held.err())));
                remove_all(&[next], &mut warnings);
                return warnings;
            };
            for folder in carried {
                let made = clone_tree(
                    place,
                    &format!("{SLOT}/{folder}"),
                    place,
                    &format!("{next_name}/{folder}"),
                    None,
                );
                if let Err(error) = made {
                    let _ = fs::remove_dir_all(next.join(folder));
                    if error.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(format!(
                            "the warm start drops its copy of {folder}, which could not be \
                             carried over: {error}"
                        ));
                    }
                }
            }
        }
        // The lock alone only for the swap, so a seed never waits on a copy.
        let held = lock_file_within(&place.join(LOCK), self.lock_wait, LOCK_POLL);
        let Ok(Some(lock)) = held else {
            warnings.push(not_replaced(self.unlocked(held.err())));
            remove_all(&[next], &mut warnings);
            return warnings;
        };
        let mut trash = leftovers(place, &next);
        let slot = place.join(SLOT);
        let replaced = place.join(format!("{TRASH}{}", unique()));
        let had_slot = fs::symlink_metadata(&slot).is_ok();
        let swapped = (if had_slot {
            fs::rename(&slot, &replaced)
        } else {
            Ok(())
        })
        .and_then(|()| fs::rename(&next, &slot));
        match swapped {
            Ok(()) => {
                if had_slot {
                    trash.push(replaced);
                }
            }
            Err(error) => {
                warnings.push(format!("the warm start's copy is not replaced: {error}"));
                trash.push(next);
                if had_slot && fs::symlink_metadata(&slot).is_err() {
                    let _ = fs::rename(&replaced, &slot);
                }
            }
        }
        drop(lock);
        remove_all(&trash, &mut warnings);
        warnings
    }

    /// Moves `worktree`'s folders into `kept`, after a gate place's check
    /// whose isolation held, red or green (OWL-686), so that place's next
    /// worktree, at the same path, starts from them ([`Warm::start`]). What
    /// `kept` held is replaced. Nothing on systems that confine no run.
    /// `git` runs as the agent. Returns the warnings.
    pub(crate) fn keep(&self, git: &Git, worktree: &Path, kept: &Path) -> Vec<String> {
        if !cfg!(any(target_os = "macos", target_os = "linux")) || self.folders.is_empty() {
            return Vec::new();
        }
        let (built, mut warnings) = self.built(git, worktree, "this gate place keeps no build of");
        if built.is_empty() {
            return warnings;
        }
        if fs::symlink_metadata(kept).is_ok()
            && let Err(error) = fs::remove_dir_all(kept)
        {
            warnings.push(format!(
                "this gate place keeps no build: {} could not be removed ({error}); remove it",
                kept.display()
            ));
            return warnings;
        }
        if let Err(error) = fs::create_dir_all(kept) {
            warnings.push(format!(
                "this gate place keeps no build: {}: {error}",
                kept.display()
            ));
            return warnings;
        }
        for folder in built {
            if let Err(error) = move_tree(worktree, folder, kept, folder) {
                warnings.push(format!(
                    "this gate place keeps no build of {folder}: {error}"
                ));
            }
        }
        warnings
    }

    /// The declared folders `worktree` holds as folders git ignores, and a
    /// warning, starting with `skipped`, for each other one it holds.
    fn built(&self, git: &Git, worktree: &Path, skipped: &str) -> (Vec<&String>, Vec<String>) {
        let mut built = Vec::new();
        let mut warnings = Vec::new();
        for folder in &self.folders {
            match fs::symlink_metadata(worktree.join(folder)) {
                Err(_) => continue,
                Ok(meta) if !meta.is_dir() => {
                    warnings.push(format!("{skipped} {folder}, which is not a folder here"));
                    continue;
                }
                Ok(_) => {}
            }
            match ignored(git, worktree, folder) {
                Ok(true) => built.push(folder),
                Ok(false) => warnings.push(format!(
                    "{skipped} {folder}, which git does not ignore here"
                )),
                Err(why) => warnings.push(format!("{skipped} {folder}: {why}")),
            }
        }
        (built, warnings)
    }

    /// Why the lock was not had.
    fn unlocked(&self, error: Option<std::io::Error>) -> String {
        match error {
            Some(error) => format!("could not take its lock: {error}"),
            None => format!(
                "found its copy locked for {} s by another run",
                self.lock_wait.as_secs()
            ),
        }
    }
}

/// Moves `folder` of the kept build `kept` back into `worktree`, then ages
/// it to `floor`. Whether it is there: a folder `kept` lacks, or one that
/// could not be moved or aged, is left to the slot, with a warning for the
/// latter two.
fn restore(
    kept: &Path,
    worktree: &Path,
    folder: &str,
    floor: SystemTime,
    warnings: &mut Vec<String>,
) -> bool {
    match move_tree(kept, folder, worktree, folder) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            warnings.push(format!(
                "this gate place's kept build of {folder} could not be moved back: {error}"
            ));
            return false;
        }
    }
    match age_tree(worktree, folder, floor) {
        Ok(()) => true,
        Err(error) => {
            let _ = fs::remove_dir_all(worktree.join(folder));
            warnings.push(format!(
                "this gate place's kept build of {folder} could not be aged, so it is dropped: \
                 {error}"
            ));
            false
        }
    }
}

/// Removes what is left of a kept build, a warning when it stays.
fn drop_kept(kept: Option<&Path>, warnings: &mut Vec<String>) {
    if let Some(kept) = kept
        && let Err(error) = fs::remove_dir_all(kept)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warnings.push(format!(
            "this gate place's kept build at {} could not be removed ({error}); remove it",
            kept.display()
        ));
    }
}

/// The project's [`PLACE`] under the cache directory `cache_dir`.
pub fn place(cache_dir: &Path, repo: &Repo) -> PathBuf {
    crate::run_caches::tree(cache_dir, repo).join(PLACE)
}

/// The time every copied file is aged to: one second before the oldest
/// file git tracks or lists as untracked in `worktree`. `None` when the
/// worktree holds a path git ignores, a submodule, or no file: no seed then.
fn pristine_floor(git: &Git, worktree: &Path) -> Result<Option<SystemTime>, String> {
    let listed = |args: &[&str]| -> Result<Vec<Vec<u8>>, String> {
        let out = git
            .run(worktree, &agent_git_args(args))
            .map_err(|e| e.to_string())?;
        Ok(out
            .split(|&b| b == 0)
            .filter(|entry| !entry.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    };
    let ignored = listed(&[
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
    ])?;
    if !ignored.is_empty() {
        return Ok(None);
    }
    // `<mode> <object> <stage>\t<path>`; a submodule's mode is 160000.
    let mut paths = Vec::new();
    for entry in listed(&["ls-files", "-z", "--stage"])? {
        if entry.starts_with(b"160000 ") {
            return Ok(None);
        }
        if let Some(tab) = entry.iter().position(|&b| b == b'\t') {
            paths.push(entry[tab + 1..].to_vec());
        }
    }
    paths.extend(listed(&[
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
    ])?);
    let oldest = paths
        .iter()
        .filter_map(|path| {
            let path = worktree.join(String::from_utf8_lossy(path).as_ref());
            fs::symlink_metadata(path).ok()?.modified().ok()
        })
        .min();
    Ok(oldest.map(|oldest| oldest - Duration::from_secs(1)))
}

/// Whether git ignores `folder` in `worktree`, as a folder.
fn ignored(git: &Git, worktree: &Path, folder: &str) -> Result<bool, String> {
    let path = format!("{folder}/");
    let out = git
        .output(
            worktree,
            &agent_git_args(&["check-ignore", "-q", "--", &path]),
            None,
        )
        .map_err(|e| e.to_string())?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git check-ignore failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// What a replacement cut short left in `place`, `own` aside: copies being
/// made and replaced copies, older than [`TRASH_AGE`], since a younger one
/// may be another replacement's still under way.
fn leftovers(place: &Path, own: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(place) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let old = || {
                entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > TRASH_AGE)
            };
            entry.path() != own && (name.starts_with(NEXT) || name.starts_with(TRASH)) && old()
        })
        .map(|entry| entry.path())
        .collect()
}

/// Removes each of `paths`, a warning for one that stays.
fn remove_all(paths: &[PathBuf], warnings: &mut Vec<String>) {
    for path in paths {
        match fs::remove_dir_all(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => warnings.push(format!(
                "the warm start could not remove {}: {error}",
                path.display()
            )),
            _ => {}
        }
    }
}

/// A name no other replacement takes.
fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::process::Command;

    use super::*;

    /// A repository whose `.gitignore` ignores `target/` and `web/target/`,
    /// its worktrees, and the warm start of `folders` under its caches.
    struct Bench {
        _base: tempfile::TempDir,
        root: PathBuf,
        warm: Warm,
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=owl",
                "-c",
                "user.email=owl@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn git() -> Git {
        Git::with_setup("git", |command| {
            command
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
        })
    }

    impl Bench {
        fn new(folders: &[&str]) -> Self {
            let base = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(base.path()).unwrap();
            let main = root.join("main");
            fs::create_dir_all(main.join("web")).unwrap();
            git_in(&main, &["init", "-q"]);
            fs::write(main.join(".gitignore"), "target/\n").unwrap();
            fs::write(main.join("lib.rs"), "fn f() {}\n").unwrap();
            fs::write(main.join("web/app.js"), "x\n").unwrap();
            git_in(&main, &["add", "."]);
            git_in(&main, &["commit", "-q", "-m", "start"]);
            let repo = Repo::parse("acme/web").unwrap();
            let folders: Vec<String> = folders.iter().map(|f| (*f).to_owned()).collect();
            let warm = Warm::new(Some(&root.join("caches")), &repo, &folders);
            Self {
                _base: base,
                root,
                warm,
            }
        }

        /// A new worktree `name`, as `git worktree add` writes it.
        fn worktree(&self, name: &str) -> PathBuf {
            git_in(
                &self.root.join("main"),
                &["worktree", "add", "-q", "-b", name, &format!("../{name}")],
            );
            self.root.join(name)
        }

        fn slot(&self) -> PathBuf {
            self.warm.place().unwrap().join(SLOT)
        }
    }

    /// Writes `files` under `dir`, made new now.
    fn build(dir: &Path, files: &[&str]) {
        for file in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
    }

    fn modified(path: &Path) -> SystemTime {
        fs::symlink_metadata(path).unwrap().modified().unwrap()
    }

    /// Every file and folder under `dir`, from it.
    fn listed(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(at) = pending.pop() {
            for entry in fs::read_dir(&at).unwrap().flatten() {
                let path = entry.path();
                found.push(path.strip_prefix(dir).unwrap().display().to_string());
                if entry.file_type().unwrap().is_dir() {
                    pending.push(path);
                }
            }
        }
        found.sort();
        found
    }

    /// OWL-678: a gate's worktree fills the slot; a new worktree gets a copy
    /// of it, every file aged below the worktree's own oldest source, though
    /// the build that filled the slot came after that worktree was made; a
    /// folder the next worktree lacks is carried over to the next slot.
    #[test]
    fn a_worktree_starts_from_the_slot_aged_below_its_sources() {
        let bench = Bench::new(&["target", "web/target"]);
        let first = bench.worktree("owl-1");
        let second = bench.worktree("owl-2");
        build(
            &first,
            &["target/debug/deps/libdep.rlib", "web/target/out.js"],
        );
        assert_eq!(bench.warm.publish(&git(), &first), Vec::<String>::new());
        for folder in ["target", "web/target"] {
            assert_eq!(
                listed(&bench.slot().join(folder)),
                listed(&first.join(folder))
            );
        }

        assert_eq!(bench.warm.seed(&git(), &second), Vec::<String>::new());
        let oldest = [".gitignore", "lib.rs", "web/app.js"]
            .map(|file| modified(&second.join(file)))
            .into_iter()
            .min()
            .unwrap();
        for folder in ["target", "web/target"] {
            assert_eq!(listed(&second.join(folder)), listed(&first.join(folder)));
            for path in listed(&second.join(folder)) {
                let at = modified(&second.join(folder).join(&path));
                assert!(at < oldest, "{folder}/{path} is not older than the sources");
            }
        }
        // The donor is left as it was.
        assert!(modified(&first.join("target/debug/deps/libdep.rlib")) > oldest);

        // A worktree without `web/target` keeps the slot's copy of it.
        let third = bench.worktree("owl-3");
        fs::remove_dir_all(second.join("web/target")).unwrap();
        build(&second, &["target/second"]);
        assert_eq!(bench.warm.publish(&git(), &second), Vec::<String>::new());
        assert!(bench.slot().join("target/second").is_file());
        assert!(bench.slot().join("web/target/out.js").is_file());
        assert_eq!(bench.warm.seed(&git(), &third), Vec::<String>::new());
        assert!(third.join("web/target/out.js").is_file());
        let left: Vec<String> = fs::read_dir(bench.warm.place().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            left.iter().all(|name| name == SLOT || name == LOCK),
            "{left:?}"
        );
    }

    /// OWL-686: a gate place's build is moved out after its check, and back
    /// into the next worktree made at the same path, aged below its sources;
    /// a folder the kept build lacks comes from the slot, and `kept` is gone
    /// once the worktree has started.
    #[test]
    fn a_kept_build_goes_back_into_the_next_worktree_at_its_path_aged() {
        let bench = Bench::new(&["target", "web/target"]);
        let main = bench.root.join("main");
        let first = bench.worktree("gate");
        build(&first, &["target/debug/app", "web/target/out.js"]);
        assert_eq!(bench.warm.publish(&git(), &first), Vec::<String>::new());
        build(&first, &["target/debug/incremental/s-1"]);
        let kept = bench.root.join("kept");
        assert_eq!(bench.warm.keep(&git(), &first, &kept), Vec::<String>::new());
        assert!(!first.join("target").exists() && !first.join("web/target").exists());
        assert!(kept.join("target/debug/incremental/s-1").is_file());
        fs::remove_dir_all(kept.join("web")).unwrap();

        // The place's next check: the worktree removed and made again there.
        fs::remove_dir_all(&first).unwrap();
        git_in(&main, &["worktree", "prune"]);
        git_in(&main, &["worktree", "add", "-q", "-b", "gate-2", "../gate"]);
        assert_eq!(
            bench.warm.start(&git(), &first, Some(&kept)),
            Vec::<String>::new()
        );
        assert!(!kept.exists());
        assert!(first.join("target/debug/incremental/s-1").is_file());
        assert!(first.join("web/target/out.js").is_file());
        let oldest = [".gitignore", "lib.rs", "web/app.js"]
            .map(|file| modified(&first.join(file)))
            .into_iter()
            .min()
            .unwrap();
        for path in listed(&first.join("target")) {
            let at = modified(&first.join("target").join(&path));
            assert!(at < oldest, "target/{path} is not older than the sources");
        }
    }

    /// OWL-686: what git does not ignore, or a link, is not kept; a kept
    /// folder git no longer ignores is dropped with a warning, and `kept`
    /// removed; nothing is kept for a project that declares no folder.
    #[test]
    fn a_kept_build_git_does_not_ignore_or_a_link_is_not_kept() {
        use std::os::unix::fs::symlink;
        let bench = Bench::new(&["target", "web"]);
        let kept = bench.root.join("kept");
        let first = bench.worktree("gate");
        build(&first, &["target/x"]);
        let warnings = bench.warm.keep(&git(), &first, &kept);
        assert!(
            warnings.len() == 1
                && warnings[0]
                    == "this gate place keeps no build of web, which git does not ignore here",
            "{warnings:?}"
        );
        assert!(kept.join("target/x").is_file() && first.join("web/app.js").is_file());

        let outside = bench.root.join("outside");
        build(&outside, &["target/secret"]);
        let linked = bench.worktree("linked");
        symlink(outside.join("target"), linked.join("target")).unwrap();
        let warnings = bench.warm.keep(&git(), &linked, &kept);
        assert!(
            warnings.len() == 2 && warnings[0].contains("target, which is not a folder here"),
            "{warnings:?}"
        );
        assert_eq!(listed(&outside), ["target", "target/secret"]);
        assert!(kept.join("target/x").is_file(), "the kept build stays");

        // `web/build` is not ignored: what is kept of it is dropped.
        let other = Bench::new(&["target", "web/build"]);
        let kept = other.root.join("kept");
        build(&kept, &["target/y", "web/build/z"]);
        let fresh = other.worktree("gate");
        let warnings = other.warm.start(&git(), &fresh, Some(&kept));
        assert!(
            warnings.len() == 1
                && warnings[0].contains("skips web/build, which git does not ignore"),
            "{warnings:?}"
        );
        assert!(fresh.join("target/y").is_file() && !fresh.join("web/build").exists());
        assert!(!kept.exists());
        build(&kept, &["target/y"]);
        let none = Warm::new(Some(&other.root), &Repo::parse("acme/web").unwrap(), &[]);
        let bare = other.worktree("bare");
        build(&bare, &["target/w"]);
        assert_eq!(none.keep(&git(), &bare, &kept), Vec::<String>::new());
        assert_eq!(none.start(&git(), &bare, Some(&kept)), Vec::<String>::new());
        assert!(!kept.exists() && bare.join("target/w").is_file());
    }

    /// OWL-678: a worktree that holds anything git ignores keeps what it has
    /// and says nothing; a folder git does not ignore is neither copied nor
    /// kept, with a warning; nothing declared, nothing done.
    #[test]
    fn a_worktree_with_a_build_or_a_folder_git_keeps_is_left_as_it_is() {
        let bench = Bench::new(&["target", "web"]);
        let first = bench.worktree("owl-1");
        build(&first, &["target/x"]);
        let warnings = bench.warm.publish(&git(), &first);
        assert!(
            warnings.len() == 1 && warnings[0].contains("web, which git does not ignore"),
            "{warnings:?}"
        );
        assert!(!bench.slot().join("web").exists());
        let kept = bench.worktree("owl-2");
        build(&kept, &["target/own"]);
        assert_eq!(bench.warm.seed(&git(), &kept), Vec::<String>::new());
        assert_eq!(listed(&kept.join("target")), ["own"]);
        let ignored_file = bench.worktree("owl-3");
        fs::write(bench.root.join("main/.git/info/exclude"), "*.swp\n").unwrap();
        build(&ignored_file, &["notes.swp"]);
        assert_eq!(bench.warm.seed(&git(), &ignored_file), Vec::<String>::new());
        assert!(!ignored_file.join("target").exists());
        let none = Warm::new(Some(&bench.root), &Repo::parse("acme/web").unwrap(), &[]);
        let fresh = bench.worktree("owl-4");
        assert_eq!(none.seed(&git(), &fresh), Vec::<String>::new());
        assert!(!fresh.join("target").exists());
    }

    /// OWL-678: no link is followed: a worktree's folder that is a link is
    /// not published, and a slot whose folder lies through a link is not
    /// copied, its target left as it was.
    #[test]
    fn a_link_in_the_way_copies_nothing() {
        use std::os::unix::fs::symlink;
        let bench = Bench::new(&["target"]);
        let outside = bench.root.join("outside");
        build(&outside, &["target/secret"]);
        let first = bench.worktree("owl-1");
        symlink(outside.join("target"), first.join("target")).unwrap();
        let warnings = bench.warm.publish(&git(), &first);
        assert!(
            warnings.len() == 1 && warnings[0].contains("not a folder here"),
            "{warnings:?}"
        );
        assert!(!bench.slot().exists());
        fs::create_dir_all(bench.warm.place().unwrap()).unwrap();
        symlink(&outside, bench.slot()).unwrap();
        let second = bench.worktree("owl-2");
        let warnings = bench.warm.seed(&git(), &second);
        assert!(
            warnings.len() == 1 && warnings[0].contains("is not a folder"),
            "{warnings:?}"
        );
        assert!(!second.join("target").exists());
        // A folder of the slot that is a link refuses its copy alone.
        fs::remove_file(bench.slot()).unwrap();
        fs::create_dir_all(bench.slot()).unwrap();
        symlink(outside.join("target"), bench.slot().join("target")).unwrap();
        let warnings = bench.warm.seed(&git(), &second);
        assert!(
            warnings.len() == 1 && warnings[0].contains("could not copy target"),
            "{warnings:?}"
        );
        assert!(!second.join("target").exists());
        assert_eq!(listed(&outside), ["target", "target/secret"]);
    }

    /// OWL-678: a lock another holds skips the seed and the replacement
    /// with a warning once the wait is spent, and leaves both as they were.
    #[test]
    fn a_held_lock_skips_with_a_warning() {
        let bench = Bench::new(&["target"]);
        let first = bench.worktree("owl-1");
        build(&first, &["target/x"]);
        assert_eq!(bench.warm.publish(&git(), &first), Vec::<String>::new());
        let warm = bench
            .warm
            .clone()
            .with_lock_wait(Duration::from_millis(100));
        let lock = warm.place().unwrap().join(LOCK);

        let held = lock_file_within(&lock, Duration::ZERO, LOCK_POLL).unwrap();
        let second = bench.worktree("owl-2");
        let warnings = warm.seed(&git(), &second);
        assert!(
            warnings.len() == 1 && warnings[0].contains("locked for 0 s"),
            "{warnings:?}"
        );
        assert!(!second.join("target").exists());
        drop(held);

        let shared = lock_file_shared_within(&lock, Duration::ZERO, LOCK_POLL).unwrap();
        build(&first, &["target/y"]);
        let warnings = warm.publish(&git(), &first);
        assert!(
            warnings.len() == 1 && warnings[0].contains("is not replaced"),
            "{warnings:?}"
        );
        assert!(!bench.slot().join("target/y").exists());
        drop(shared);
    }

    /// OWL-678: seeds and replacements at once: every seed gets the whole of
    /// one slot, never part of one, and no call fails.
    #[test]
    fn seeds_and_replacements_at_once_never_copy_part_of_a_slot() {
        let bench = Bench::new(&["target"]);
        let donors: Vec<PathBuf> = (0..2)
            .map(|i| {
                let donor = bench.worktree(&format!("donor-{i}"));
                let files: Vec<String> = (0..40).map(|f| format!("target/{i}/f{f}")).collect();
                let files: Vec<&str> = files.iter().map(String::as_str).collect();
                build(&donor, &files);
                donor
            })
            .collect();
        assert_eq!(bench.warm.publish(&git(), &donors[0]), Vec::<String>::new());
        let seeded: Vec<PathBuf> = (0..4)
            .map(|i| bench.worktree(&format!("owl-{i}")))
            .collect();
        std::thread::scope(|scope| {
            for donor in &donors {
                let warm = &bench.warm;
                scope.spawn(move || {
                    for _ in 0..3 {
                        assert_eq!(warm.publish(&git(), donor), Vec::<String>::new());
                    }
                });
            }
            for worktree in &seeded {
                let warm = &bench.warm;
                scope.spawn(move || assert_eq!(warm.seed(&git(), worktree), Vec::<String>::new()));
            }
        });
        for worktree in &seeded {
            let copied = listed(&worktree.join("target"));
            assert!(
                copied == listed(&donors[0].join("target"))
                    || copied == listed(&donors[1].join("target")),
                "{copied:?}"
            );
        }
    }
}
