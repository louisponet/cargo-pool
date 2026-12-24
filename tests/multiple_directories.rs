use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Tests that set the disk limit just above or below current usage hold this exclusively, so no
/// other test writes to the disk in between.
static DISK: RwLock<()> = RwLock::new(());

enum DiskGuard {
    Shared(#[allow(dead_code)] RwLockReadGuard<'static, ()>),
    Exclusive(#[allow(dead_code)] RwLockWriteGuard<'static, ()>),
}

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    roots: [PathBuf; 2],
    _disk: DiskGuard,
}

impl Fixture {
    fn new() -> Self {
        Self::with(DiskGuard::Shared(DISK.read().unwrap_or_else(|e| e.into_inner())))
    }

    /// For tests that set the disk limit relative to current usage.
    fn exclusive() -> Self {
        Self::with(DiskGuard::Exclusive(DISK.write().unwrap_or_else(|e| e.into_inner())))
    }

    fn with(disk: DiskGuard) -> Self {
        // Tests released together by `DISK` can read the same clock tick.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cargo-pool-test-{}-{stamp}-{n}", std::process::id()));
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        let fixture = Self { roots: [dir.join("pool one"), dir.join("pool two")], dir, repo, _disk: disk };
        fs::write(fixture.repo.join("Cargo.toml"), "[package]\nname = \"example\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(fixture.repo.join("src/main.rs"), "fn main() {}\n").unwrap();
        fixture.git(&fixture.repo, &["init", "-q"]);
        fixture.git(&fixture.repo, &["add", "."]);
        fixture.git(&fixture.repo, &["commit", "-qm", "initial"]);
        fixture
    }

    fn command(&self, program: &str, cwd: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd)
            .env("HOME", &self.dir)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("CARGO_HOME", self.dir.join(".cargo"))
            .env("GIT_CONFIG_GLOBAL", self.dir.join(".gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("CARGO_POOL_MAX_DISK_PERCENT", "100")
            .env_remove("CARGO_POOL_DIR")
            .env_remove("CARGO_POOL_DIRS")
            .env_remove("CARGO_POOL_IDLE_LEASE_DAYS")
            .env_remove("CARGO_POOL_RUSTC_WRAPPER")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR");
        cmd
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        success(self.command("git", cwd).args(["-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap())
    }

    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        self.git(&self.repo, &["worktree", "add", "-qb", name, path.to_str().unwrap()]);
        path
    }

    fn pool(&self, cwd: &Path, roots: &[PathBuf], args: &[&str]) -> String {
        success(
            self.command(env!("CARGO_BIN_EXE_cargo-pool"), cwd)
                .env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap())
                .args(args)
                .output()
                .unwrap(),
        )
    }
}

fn remove_dir_all_retry(path: &Path) {
    for _ in 0..50 {
        match fs::remove_dir_all(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => panic!("remove_dir_all({}): {e}", path.display()),
        }
    }
    fs::remove_dir_all(path).unwrap();
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for root in &self.roots {
            if !root.starts_with(&self.dir) && root.exists() {
                remove_dir_all_retry(root);
            }
        }
        remove_dir_all_retry(&self.dir);
    }
}

/// The disk limit, in percent, that leaves `room` bytes to write on `root`'s filesystem (or
/// needs that many freed, if negative).
fn limit_with_room(root: &Path, room: i64) -> f64 {
    let path = std::ffi::CString::new(root.as_os_str().as_encoded_bytes()).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut st) }, 0);
    let used = ((st.f_blocks - st.f_bfree) * st.f_frsize) as i64;
    let avail = (st.f_bavail * st.f_frsize) as i64;
    100.0 * (used + room) as f64 / (used + avail) as f64
}

/// The events a pool recorded, given the target dir of one of its slots.
fn events(target: &Path) -> Vec<serde_json::Value> {
    let log = target.parent().unwrap().parent().unwrap().parent().unwrap().join("events.jsonl");
    fs::read_to_string(log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn reuses_slots_and_preserves_attachments_across_directories() {
    let f = Fixture::new();
    let a = f.worktree("a");
    let b = f.worktree("b");
    let c = f.worktree("c");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let original = fs::read_link(a.join("target")).unwrap();
    f.pool(&a, &f.roots[..1], &["detach"]);
    f.pool(&b, &f.roots[1..], &["attach", "--no-seed"]);
    let other = fs::read_link(b.join("target")).unwrap();
    f.pool(&c, &f.roots, &["attach", "--no-seed"]);
    assert_eq!(fs::read_link(c.join("target")).unwrap(), original);
    f.pool(&b, &f.roots, &["attach"]);
    assert_eq!(fs::read_link(b.join("target")).unwrap(), other);
    let status = f.pool(&b, &f.roots, &["status"]);
    for root in &f.roots {
        assert!(status.contains(root.to_str().unwrap()));
    }
    let status = f.pool(&f.dir, &f.roots, &["status"]);
    assert!(status.contains("pool one") && status.contains("pool two"));
    for wt in [&b, &c] {
        f.pool(wt, &f.roots, &["detach"]);
    }
    for target in [&original, &other] {
        let meta = target.parent().unwrap().join("slot.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        json["last_used"] = 0.into();
        fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
    }
    f.pool(&b, &f.roots, &["gc", "--max-age-days", "0", "--dry-run"]);
    assert!(original.exists() && other.exists());
    f.pool(&b, &f.roots, &["gc", "--max-age-days", "0"]);
    assert!(!original.exists() && !other.exists());
}

#[test]
fn seeds_from_another_directory_and_tracks_builds_there() {
    let f = Fixture::new();
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    fs::write(a.join("target/cached-artifact"), "warm").unwrap();
    let triple = "x86_64-unknown-linux-gnu/debug";
    for dir in [
        "debug/.fingerprint",
        "debug/incremental/example-0123",
        "debug/deps",
        "wasm/debug/incremental",
        &format!("{triple}/.fingerprint"),
        &format!("{triple}/incremental"),
    ] {
        fs::create_dir_all(a.join("target").join(dir)).unwrap();
    }
    fs::write(a.join("target/debug/deps/example-0123"), "bin").unwrap();
    fs::hard_link(a.join("target/debug/deps/example-0123"), a.join("target/debug/deps/copy-0123")).unwrap();
    fs::create_dir(a.join("target/.rustc_info.json")).unwrap();
    f.pool(&b, &f.roots[1..], &["attach"]);
    let target = fs::read_link(b.join("target")).unwrap();
    f.pool(&b, &f.roots, &["/bin/true", "-vV"]);
    assert_eq!(fs::read_to_string(target.join("cached-artifact")).unwrap(), "warm");
    assert!(!target.join(".rustc_info.json").is_dir(), "a failed probe's guard must not disable another slot's cache");
    assert!(target.join("debug/.fingerprint").exists() && target.join(triple).join(".fingerprint").exists());
    assert!(!target.join("debug/incremental").exists(), "incremental caches are not seeded");
    assert!(!target.join(triple).join("incremental").exists(), "nor under a target triple");
    assert!(target.join("wasm/debug/incremental").exists(), "a dir without fingerprints is copied whole");
    let ino = |p: &str| fs::metadata(target.join(p)).unwrap().ino();
    assert_eq!(ino("debug/deps/copy-0123"), ino("debug/deps/example-0123"), "hard links survive the copy");
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(target.parent().unwrap().join("slot.json")).unwrap()).unwrap();
    assert_eq!(metadata["seed_pending"], false);
    let out = target.join("debug/deps");
    fs::create_dir_all(&out).unwrap();
    let lock = fs::File::create(target.parent().unwrap().join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    f.pool(&b, &f.roots, &["/bin/true", "--out-dir", out.to_str().unwrap()]);
    assert!(target.parent().unwrap().join("last-compile").exists());
}

#[test]
fn seeds_only_units_the_receiving_lockfile_can_use() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    let lock = |version: &str| format!("version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"{version}\"\n");
    fs::write(a.join("Cargo.lock"), lock("1.0.1")).unwrap();
    fs::write(b.join("Cargo.lock"), lock("1.0.2")).unwrap();
    let debug = a.join("target/debug");
    for (hash, version) in [("1111111111111111", "1.0.1"), ("2222222222222222", "1.0.2")] {
        let fingerprint = debug.join(format!(".fingerprint/serde-{hash}"));
        fs::create_dir_all(&fingerprint).unwrap();
        fs::create_dir_all(debug.join("deps")).unwrap();
        fs::write(fingerprint.join("lib-serde.json"), "{\"deps\":[]}").unwrap();
        fs::write(debug.join(format!("deps/libserde-{hash}.rlib")), "").unwrap();
        fs::write(
            debug.join(format!("deps/serde-{hash}.d")),
            format!("/t/libserde-{hash}.rmeta: /c/registry/src/index.crates.io-0123/serde-{version}/src/lib.rs\n"),
        )
        .unwrap();
    }
    f.pool(&b, roots, &["attach"]);
    f.pool(&b, roots, &["/bin/true", "-vV"]);
    let target = fs::read_link(b.join("target")).unwrap();
    assert!(target.join("debug/.fingerprint/serde-2222222222222222").exists());
    assert!(target.join("debug/deps/libserde-2222222222222222.rlib").exists());
    assert!(!target.join("debug/.fingerprint/serde-1111111111111111").exists());
    assert!(!target.join("debug/deps/libserde-1111111111111111.rlib").exists());
    assert!(debug.join("deps/libserde-1111111111111111.rlib").exists(), "the source keeps its units");
}

#[test]
fn global_directories_and_legacy_environment_override() {
    let f = Fixture::new();
    let a = f.worktree("a");
    let b = f.worktree("b");
    let local_config = f.dir.join(".gitconfig.local");
    f.git(&f.repo, &["config", "--global", "include.path", local_config.to_str().unwrap()]);
    for root in &f.roots {
        f.git(
            &f.repo,
            &[
                "config",
                "--file",
                local_config.to_str().unwrap(),
                "--add",
                "cargo-pool.directory",
                root.to_str().unwrap(),
            ],
        );
    }
    let run = |cwd: &Path, single: Option<&Path>, multiple: Option<&[PathBuf]>| {
        let mut cmd = f.command(env!("CARGO_BIN_EXE_cargo-pool"), cwd);
        if let Some(root) = single {
            cmd.env("CARGO_POOL_DIR", root);
        }
        if let Some(roots) = multiple {
            cmd.env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap());
        }
        success(cmd.args(["attach", "--no-seed"]).output().unwrap())
    };
    run(&a, Some(&f.roots[0]), None);
    assert!(fs::read_link(a.join("target")).unwrap().starts_with(&f.roots[0]));
    run(&b, Some(&f.roots[0]), Some(&f.roots[1..]));
    assert!(fs::read_link(b.join("target")).unwrap().starts_with(&f.roots[1]));
    let status = success(f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a).arg("status").output().unwrap());
    assert!(status.contains("pool one") && status.contains("pool two"));
}

#[test]
fn allocates_new_slots_by_available_space() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        eprintln!("requires /dev/shm on a separate filesystem");
        return;
    }
    f.roots[1] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    for root in &f.roots {
        fs::create_dir_all(root).unwrap();
    }
    let available = |path: &Path| {
        let output = success(Command::new("df").args(["-B1", "--output=avail"]).arg(path).output().unwrap());
        output.lines().last().unwrap().trim().parse::<u64>().unwrap()
    };
    if available(&f.roots[0]) > available(&f.roots[1]) {
        f.roots.reverse();
    }
    let a = f.worktree("a");
    f.pool(&a, &f.roots, &["attach", "--no-seed"]);
    let a_target = fs::read_link(a.join("target")).unwrap();
    assert!(a_target.starts_with(&f.roots[1]), "new slot should use the filesystem with more free space");
}

#[test]
fn builds_clean_every_filesystem_over_the_limit() {
    let mut f = Fixture::exclusive();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        eprintln!("requires /dev/shm on a separate filesystem");
        return;
    }
    f.roots[1] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    for root in &f.roots {
        fs::create_dir_all(root).unwrap();
    }
    // Only the filesystem the build doesn't write to is over the limit.
    let used = |root: &Path| limit_with_room(root, 0);
    if used(&f.roots[0]) < used(&f.roots[1]) {
        f.roots.reverse();
    }
    let limit = (used(&f.roots[0]) + used(&f.roots[1])) / 2.0;
    let (full, roomy) = (&f.roots[..1], &f.roots[1..]);
    let a = f.worktree("a");
    f.pool(&a, roomy, &["attach", "--no-seed"]);
    let a_target = fs::read_link(a.join("target")).unwrap();
    let mut free = vec![];
    for (name, roots) in [("b", full), ("c", roomy)] {
        let wt = f.worktree(name);
        f.pool(&wt, roots, &["attach", "--no-seed"]);
        free.push(fs::read_link(wt.join("target")).unwrap());
        f.pool(&wt, &f.roots, &["detach"]);
    }
    let out = a_target.join("debug/deps");
    fs::create_dir_all(&out).unwrap();
    let lock = fs::File::create(a_target.parent().unwrap().join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIRS", std::env::join_paths(&f.roots).unwrap())
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
            .args(["/bin/true", "--out-dir", out.to_str().unwrap()])
            .output()
            .unwrap(),
    );
    assert!(!free[0].exists(), "cleanup should free the full filesystem, though the build writes elsewhere");
    assert!(free[1].exists(), "cleanup should leave a filesystem under the limit alone");
    assert!(a_target.exists(), "cleanup should preserve the active slot");
}

#[test]
fn default_pool_still_uses_xdg_cache_home() {
    let f = Fixture::new();
    let a = f.worktree("a");
    success(f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a).args(["attach", "--no-seed"]).output().unwrap());
    assert!(fs::read_link(a.join("target")).unwrap().starts_with(f.dir.join("cache/cargo-pool")));
}

#[test]
fn records_metrics() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    fs::write(a.join("target/cached-artifact"), "warm").unwrap();
    f.pool(&b, roots, &["attach"]);
    f.pool(&b, roots, &["/bin/true", "-vV"]);
    let target = fs::read_link(b.join("target")).unwrap();
    let slot = target.parent().unwrap();
    let out = target.join("debug/deps");
    fs::create_dir_all(&out).unwrap();
    {
        // Keep the wrapper from spawning the background waiter; run it ourselves below.
        let lock = fs::File::create(slot.join("snapshot.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        for _ in 0..2 {
            f.pool(&b, roots, &["/bin/true", "--out-dir", out.to_str().unwrap()]);
        }
    }
    f.pool(&b, roots, &["snapshot-after-build", slot.to_str().unwrap()]);
    f.pool(&a, roots, &["detach"]);
    let c = f.worktree("c");
    f.pool(&c, roots, &["attach"]);
    let stats = f.pool(&c, roots, &["stats"]);
    for expected in [
        "2 slots, 2 in use",
        "attached   3 worktrees: 1 to a warm slot, 2 to a new one",
        "seeded     1 of 1 new slots",
        "prepared   3 slots",
        "built      1 cargo commands, 2 units compiled",
        "snapshots  1 in the background",
        "skipped    0 seed sources",
        "trimmed    0 incremental caches",
    ] {
        assert!(stats.contains(expected), "missing {expected:?} in:\n{stats}");
    }
    assert!(f.pool(&c, roots, &["stats", "--days", "1"]).contains("attached   3 worktrees"));
}

#[test]
fn hook_leases_on_the_first_cargo_command_and_eviction_rearms_it() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    fs::write(a.join("target/cached-artifact"), "warm").unwrap();
    let warm = fs::read_link(a.join("target")).unwrap();
    f.pool(&a, roots, &["detach"]);

    let b = f.worktree("b");
    let head = f.git(&b, &["rev-parse", "HEAD"]);
    f.pool(&b, roots, &["post-checkout", "0000000000000000000000000000000000000000", head.trim(), "1"]);
    let placeholder = fs::symlink_metadata(b.join("target")).unwrap();
    assert!(placeholder.is_dir() && fs::read_dir(b.join("target")).unwrap().next().is_none(), "the hook must not lease a slot");
    assert!(f.pool(&b, roots, &["status"]).contains("free"));

    // Cargo parses the probe's stdout: attaching must not write to it.
    assert_eq!(f.pool(&b, roots, &["/bin/true", "-vV"]), "");
    assert_eq!(fs::read_link(b.join("target")).unwrap(), warm);
    assert_eq!(fs::read_to_string(b.join("target/cached-artifact")).unwrap(), "warm");

    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &b)
            .env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap())
            .env("CARGO_POOL_MAX_DISK_PERCENT", "0")
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert!(!warm.exists(), "held slots are evicted under disk pressure too");
    assert!(fs::symlink_metadata(b.join("target")).unwrap().is_dir());
    fs::create_dir_all(b.join("target/flycheck0")).unwrap();
    fs::write(b.join("target/flycheck0/stdout"), "after eviction").unwrap();
    f.pool(&b, roots, &["/bin/true", "-vV"]);
    assert!(fs::read_link(b.join("target")).unwrap().exists(), "an evicted worktree re-attaches on its next build");
    assert_eq!(fs::read_to_string(b.join("target/flycheck0/stdout")).unwrap(), "after eviction");
}

#[test]
fn deferred_attach_preserves_stray_files_with_warm_reuse_and_seeding() {
    use std::io::Write;
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    fs::write(a.join("target/value-tests.log"), "old log").unwrap();
    fs::write(a.join("target/cached-artifact"), "warm").unwrap();
    f.pool(&a, roots, &["detach"]);
    for name in ["reuse", "seed"] {
        let b = f.worktree(name);
        f.pool(&b, roots, &["attach", "--from-hook"]);
        fs::create_dir_all(b.join("target/flycheck0")).unwrap();
        fs::write(b.join("target/flycheck0/stdout"), "flycheck").unwrap();
        let mut log = fs::File::create(b.join("target/value-tests.log")).unwrap();
        log.write_all(b"before").unwrap();
        f.pool(&b, roots, &["/bin/true", "-vV"]);
        assert!(fs::read_link(b.join("target")).is_ok());
        log.write_all(b" after").unwrap();
        assert_eq!(fs::read_to_string(b.join("target/value-tests.log")).unwrap(), "before after");
        assert_eq!(fs::read_to_string(b.join("target/flycheck0/stdout")).unwrap(), "flycheck");
        assert_eq!(fs::read_to_string(b.join("target/cached-artifact")).unwrap(), "warm");
        assert!(
            fs::read_dir(b.join("target"))
                .unwrap()
                .flatten()
                .any(|e| { fs::read_to_string(e.path()).is_ok_and(|s| s == "old log") }),
            "a conflicting warm file must be preserved too"
        );
    }
}

#[test]
fn failed_deferred_attach_keeps_marker_and_retries() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach", "--from-hook"]);
    let marker = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim()).join("cargo-pool-attach");
    let blocked = f.dir.join("not-a-directory");
    fs::write(&blocked, "blocked").unwrap();
    let output = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &blocked)
        .args(["/bin/true", "-vV"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "an attach failure must not let cargo build in place");
    assert!(marker.exists(), "failed attach must remain retryable");
    f.pool(&a, roots, &["/bin/true", "-vV"]);
    assert!(fs::read_link(a.join("target")).is_ok());
    assert!(!marker.exists());
}

#[test]
fn adopts_main_target_and_reuses_its_artifacts() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    fs::create_dir_all(f.repo.join("target/debug/deps")).unwrap();
    fs::write(f.repo.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(f.repo.join("target/debug/deps/artifact"), "existing build").unwrap();
    let inode = fs::metadata(f.repo.join("target/debug/deps/artifact")).unwrap().ino();
    f.pool(&f.repo, roots, &["attach"]);
    let target = fs::read_link(f.repo.join("target")).unwrap();
    assert_eq!(fs::metadata(target.join("debug/deps/artifact")).unwrap().ino(), inode);
    f.pool(&f.repo, roots, &["detach"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach"]);
    assert_eq!(fs::read_link(a.join("target")).unwrap(), target);
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "existing build");
}

#[test]
fn adoption_refuses_a_running_build() {
    let f = Fixture::new();
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    let lock = fs::File::create(a.join("target/debug/.cargo-lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let output = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .arg("attach")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy"));
    assert!(fs::symlink_metadata(a.join("target")).unwrap().is_dir());
    let marker = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim()).join("cargo-pool-attach");
    fs::write(&marker, "").unwrap();
    let mut probe = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .args(["/bin/true", "-vV"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let waiting = probe.try_wait().unwrap().is_none();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
    let output = probe.wait_with_output().unwrap();
    assert!(waiting, "the compiler probe must wait for an unwrapped build instead of failing it");
    success(output);
    assert!(!marker.exists());
}

#[test]
fn adopted_cargo_build_stays_fresh_in_another_worktree() {
    for cross_device in [false, true] {
        let mut f = Fixture::new();
        if cross_device {
            if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
                continue;
            }
            f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
        }
        fs::write(
            f.repo.join("build.rs"),
            r#"fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            eprintln!("build script output");
            let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
            std::fs::write(out.join("payload.txt"), "generated").unwrap();
            let _ = std::fs::remove_file(out.join("config.log"));
            std::os::unix::fs::symlink(out.join("payload.txt"), out.join("config.log")).unwrap();
        }"#,
        )
        .unwrap();
        fs::write(
            f.repo.join("src/main.rs"),
            r#"fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/config.log"))); }"#,
        )
        .unwrap();
        f.git(&f.repo, &["add", "build.rs", "src/main.rs"]);
        f.git(&f.repo, &["commit", "-qm", "add build script"]);
        let roots = &f.roots[..1];
        let source = if cross_device { f.worktree("source") } else { f.repo.clone() };
        let cargo = success(Command::new("rustup").args(["which", "cargo"]).output().unwrap());
        let rustc = success(Command::new("rustup").args(["which", "rustc"]).output().unwrap());
        success(
            f.command(cargo.trim(), &source)
                .env("RUSTC", rustc.trim())
                .env("RUSTC_WRAPPER", "")
                .arg("build")
                .output()
                .unwrap(),
        );
        let rustdoc = Path::new(rustc.trim()).with_file_name("rustdoc");
        success(
            f.command(cargo.trim(), &source)
                .env("RUSTC", rustc.trim())
                .env("RUSTDOC", &rustdoc)
                .env("RUSTC_WRAPPER", "")
                .args(["doc", "--no-deps"])
                .output()
                .unwrap(),
        );
        f.pool(&source, roots, &["attach"]);
        let inode = fs::metadata(source.join("target/debug/example")).unwrap().ino();
        f.pool(&source, roots, &["detach"]);
        if cross_device {
            f.git(&f.repo, &["worktree", "remove", "--force", source.to_str().unwrap()]);
        }
        let a = f.worktree("a");
        f.pool(&a, roots, &["attach"]);
        let output = f
            .command(cargo.trim(), &a)
            .env("RUSTC", rustc.trim())
            .env("RUSTC_WRAPPER", "")
            .args(["build", "--verbose"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Fresh example"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::metadata(a.join("target/debug/example")).unwrap().ino(), inode);
        success(
            f.command(cargo.trim(), &a)
                .env("RUSTC", rustc.trim())
                .env("RUSTDOC", &rustdoc)
                .env("RUSTC_WRAPPER", "")
                .args(["doc", "--no-deps"])
                .output()
                .unwrap(),
        );
        fs::write(
            a.join("src/main.rs"),
            r#"fn main() { println!("changed {}", include_str!(concat!(env!("OUT_DIR"), "/config.log"))); }"#,
        )
        .unwrap();
        success(
            f.command(cargo.trim(), &a)
                .env("RUSTC", rustc.trim())
                .env("RUSTC_WRAPPER", "")
                .arg("build")
                .output()
                .unwrap(),
        );
        fs::write(a.join("build.rs"), "fn main() { eprintln!(\"changed build script\"); }\n").unwrap();
        success(
            f.command(cargo.trim(), &a)
                .env("RUSTC", rustc.trim())
                .env("RUSTC_WRAPPER", "")
                .arg("build")
                .output()
                .unwrap(),
        );
        if !cross_device {
            success(f.command(a.join("target/debug/example").to_str().unwrap(), &a).output().unwrap());
        }
    }
}

#[test]
fn a_worktree_that_gets_its_slot_back_does_not_run_another_worktrees_code() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let cargo = success(Command::new("rustup").args(["which", "cargo"]).output().unwrap());
    let rustc = success(Command::new("rustup").args(["which", "rustc"]).output().unwrap());
    for snapshot in [true, false] {
        let run = |wt: &Path| {
            f.pool(wt, roots, &["attach"]);
            let out = success(
                f.command(cargo.trim(), wt)
                    .env("RUSTC", rustc.trim())
                    .env("RUSTC_WRAPPER", "")
                    .args(["run", "-q"])
                    .output()
                    .unwrap(),
            );
            if snapshot {
                let target = fs::read_link(wt.join("target")).unwrap();
                f.pool(wt, roots, &["snapshot-after-build", target.parent().unwrap().to_str().unwrap()]);
            }
            f.pool(wt, roots, &["detach"]);
            out
        };
        let [a, b] = ["a", "b"].map(|name| {
            let wt = f.worktree(&format!("{name}-{snapshot}"));
            fs::write(wt.join("src/main.rs"), format!("fn main() {{ print!(\"{name}\") }}\n")).unwrap();
            wt
        });
        assert_eq!([&a, &b, &a].map(|wt| run(wt)), ["a", "b", "a"], "snapshot: {snapshot}");
    }
}

#[test]
fn a_slot_taken_over_holds_no_binary_of_another_worktree() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let cargo = success(Command::new("rustup").args(["which", "cargo"]).output().unwrap());
    let rustc = success(Command::new("rustup").args(["which", "rustc"]).output().unwrap());
    fs::create_dir(f.repo.join("examples")).unwrap();
    fs::write(f.repo.join("examples/demo.rs"), "fn main() {}\n").unwrap();
    f.git(&f.repo, &["add", "examples"]);
    f.git(&f.repo, &["commit", "-qm", "example"]);
    let build = |wt: &Path, args: &[&str]| {
        f.pool(wt, roots, &["attach"]);
        let mut cargo = f.command(cargo.trim(), wt);
        cargo.env("RUSTC", rustc.trim()).env("RUSTC_WRAPPER", "").args(args);
        success(cargo.output().unwrap());
    };
    let (a, b) = (f.worktree("a"), f.worktree("b"));
    build(&b, &["build", "--examples", "--bins"]);
    f.pool(&b, roots, &["detach"]);
    build(&a, &["check"]);
    let binaries = ["target/debug/example", "target/debug/examples/demo"].map(|p| a.join(p));
    assert_eq!(binaries.each_ref().map(|p| p.exists()), [false; 2]);
    // Cargo puts back what it still has.
    build(&a, &["build", "--examples", "--bins"]);
    assert_eq!(binaries.each_ref().map(|p| p.exists()), [true; 2]);
}

#[test]
fn profile_seeded_on_demand_holds_no_binary_of_another_worktree() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    fs::create_dir(f.repo.join("examples")).unwrap();
    fs::write(f.repo.join("examples/demo.rs"), "fn main() {}\n").unwrap();
    f.git(&f.repo, &["add", "examples"]);
    f.git(&f.repo, &["commit", "-qm", "example"]);
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let (a, b) = (f.worktree("a"), f.worktree("b"));
    let wait_snap = |wt: &Path| {
        let slot = fs::read_link(wt.join("target")).unwrap().parent().unwrap().to_path_buf();
        let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot.join("snapshot.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    };
    f.pool(&a, roots, &["attach", "--no-seed"]);
    success(f.command("cargo", &a).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build", "--release", "--examples", "--bins"]).output().unwrap());
    wait_snap(&a);
    f.pool(&b, roots, &["attach", "--no-seed"]);
    success(f.command("cargo", &b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build", "--bins"]).output().unwrap());
    wait_snap(&b);
    let _ = fs::remove_file(b.join("target/.rustc_info.json"));
    success(f.command("cargo", &b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["check", "--release"]).output().unwrap());
    assert!(b.join("target/release").is_dir(), "release profile should be seeded on demand");
    assert!(b.join("target/debug/example").exists(), "worktree's own profile binaries stay intact");
    let foreign = ["target/release/example", "target/release/examples/demo"].map(|p| b.join(p));
    assert_eq!(foreign.each_ref().map(|p| p.exists()), [false; 2]);
}

#[test]
fn adoption_across_filesystems_preserves_artifacts_and_checks_capacity() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    for name in ["fit", "no-room"] {
        let a = f.worktree(name);
        fs::create_dir_all(a.join("target/debug/deps")).unwrap();
        fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
        fs::write(a.join("target/debug/deps/artifact"), "keep me").unwrap();
        let output = f
            .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", if name == "fit" { "100" } else { "0" })
            .arg("attach")
            .output()
            .unwrap();
        if name == "fit" {
            success(output);
            assert!(fs::read_link(a.join("target")).unwrap().starts_with(&f.roots[0]));
        } else {
            assert!(!output.status.success());
            assert!(fs::symlink_metadata(a.join("target")).unwrap().is_dir());
        }
        assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "keep me");
    }
}

#[test]
fn cross_device_placeholders_attach_on_the_first_probe() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    for name in ["empty", "logs", "empty-doc", "doc-log"] {
        let a = f.worktree(name);
        f.pool(&a, roots, &["attach", "--from-hook"]);
        let mut log = if name == "logs" {
            fs::create_dir_all(a.join("target/flycheck0")).unwrap();
            fs::write(a.join("target/flycheck0/stdout"), "flycheck").unwrap();
            let mut log = fs::File::create(a.join("target/tests.log")).unwrap();
            log.write_all(b"before").unwrap();
            Some(log)
        } else {
            None
        };
        if name == "logs" {
            let bin = f.dir.join("bin");
            fs::create_dir(&bin).unwrap();
            fs::write(bin.join("cp"), "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
            let path = std::env::join_paths(
                std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let failed = f
                .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
                .env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap())
                .env("PATH", path)
                .args(["/bin/true", "-vV"])
                .output()
                .unwrap();
            assert!(!failed.status.success());
            assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "before");
            fs::create_dir_all(a.join("target/debug/deps")).unwrap();
            fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
            fs::write(a.join("target/debug/deps/artifact"), "built after failure").unwrap();
        }
        if name == "empty-doc" || name == "doc-log" {
            fs::create_dir_all(a.join("target/doc")).unwrap();
            if name == "doc-log" {
                fs::write(a.join("target/doc/stdout"), "documentation log").unwrap();
            }
        }
        f.pool(&a, roots, &["/bin/true", "-vV"]);
        assert!(fs::read_link(a.join("target")).unwrap().starts_with(&f.roots[0]));
        if name == "doc-log" {
            assert_eq!(fs::read_to_string(a.join("target/doc/stdout")).unwrap(), "documentation log");
        }
        if let Some(log) = &mut log {
            log.write_all(b" after").unwrap();
            assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "before after");
            assert_eq!(fs::read_to_string(a.join("target/flycheck0/stdout")).unwrap(), "flycheck");
            assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "built after failure");
        }
    }
}

#[test]
fn failed_adoption_retains_ownership_and_strays_after_the_pending_timeout() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let roots = &f.roots[..1];
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "cargo output").unwrap();
    let mut log = fs::File::create(a.join("target/tests.log")).unwrap();
    log.write_all(b"before").unwrap();
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(
        bin.join("cp"),
        "#!/bin/sh\nfor dest; do :; done\nmkdir -p \"$dest\"\necho partial > \"$dest/partial\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap())
        .env("PATH", path)
        .arg("attach")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("original target kept"));
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "before");
    let pool = fs::read_dir(&f.roots[0]).unwrap().next().unwrap().unwrap().path();
    let slot = pool.join("slots/0");
    assert!(!slot.join("target.adopting").exists(), "a failed copy must discard its partial output");
    let meta = slot.join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["acquired_at"] = 0.into();
    fs::write(&meta, serde_json::to_vec(&json).unwrap()).unwrap();
    let marker = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim()).join("cargo-pool-attach");
    fs::write(&marker, "").unwrap();
    assert!(marker.exists());
    let forced = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIRS", std::env::join_paths(roots).unwrap())
        .args(["attach", "--force"])
        .output()
        .unwrap();
    assert!(!forced.status.success());
    assert!(a.join("target/debug/deps/artifact").exists(), "force must refuse before deleting an adoption source");
    let b = f.worktree("b");
    f.pool(&b, roots, &["attach", "--no-seed"]);
    assert_ne!(fs::read_link(b.join("target")).unwrap(), slot.join("target"));
    f.pool(&a, roots, &["attach"]);
    assert_eq!(fs::read_link(a.join("target")).unwrap(), slot.join("target"));
    log.write_all(b" after").unwrap();
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "before after");
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "cargo output");
}

#[test]
fn detach_can_cancel_an_adoption_before_its_copy_finishes() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "warm").unwrap();
    let mut log = fs::File::create(a.join("target/tests.log")).unwrap();
    log.write_all(b"before").unwrap();
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("cp"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("PATH", path)
        .arg("attach")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let marker = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim()).join("cargo-pool-attach");
    fs::write(&marker, "").unwrap();
    fs::create_dir(a.join("target/.rustc_info.json")).unwrap();
    f.pool(&a, &f.roots[..1], &["detach"]);
    assert!(!marker.exists());
    assert!(!a.join("target/.rustc_info.json").exists(), "cancellation must restore Cargo's probe cache");
    assert!(fs::symlink_metadata(a.join("target")).unwrap().is_dir());
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "warm");
    log.write_all(b" after").unwrap();
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "before after");
    fs::create_dir(f.repo.join("target")).unwrap();
    fs::write(f.repo.join("target/cached-artifact"), "warm seed").unwrap();
    let b = f.worktree("b");
    f.pool(&b, &f.roots[..1], &["attach"]);
    f.pool(&b, &f.roots[..1], &["/bin/true", "-vV"]);
    assert_eq!(fs::read_to_string(b.join("target/cached-artifact")).unwrap(), "warm seed");
    assert!(!b.join("target/tests.log").exists());
}

#[test]
fn attach_preserves_open_logs_and_relative_links() {
    for cross_device in [false, true] {
        use std::io::Write;
        let mut f = Fixture::new();
        if cross_device {
            if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
                continue;
            }
            f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
        }
        let a = f.worktree("a");
        fs::create_dir_all(a.join("target/debug/deps")).unwrap();
        fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
        fs::write(a.join("target/debug/deps/artifact"), "cargo output").unwrap();
        fs::write(f.dir.join("external.log"), "external").unwrap();
        std::os::unix::fs::symlink("../../external.log", a.join("target/relative.log")).unwrap();
        std::os::unix::fs::symlink("../../future/out.log", a.join("target/later.log")).unwrap();
        fs::create_dir_all(a.join("target/flycheck0")).unwrap();
        std::os::unix::fs::symlink("../../../external.log", a.join("target/flycheck0/relative.log")).unwrap();
        let paths = [
            "tests.log",
            "debug/results.txt",
            "debug/tests.log",
            "debug/deps/tests.log",
            "debug/build/example/out/stdout",
        ];
        let mut logs: Vec<_> = paths
            .iter()
            .map(|p| {
                let path = a.join("target").join(p);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let mut log = fs::File::create(path).unwrap();
                log.write_all(b"before").unwrap();
                log
            })
            .collect();
        let out = a.join("target/debug/build/example/out");
        fs::write(out.join("payload.txt"), "payload").unwrap();
        std::os::unix::fs::symlink(out.join("payload.txt"), out.join("generated.txt")).unwrap();
        std::os::unix::fs::symlink(f.dir.join("external.log"), out.join("external.txt")).unwrap();
        f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
        for (path, log) in paths.iter().zip(&mut logs) {
            log.write_all(b" after").unwrap();
            assert_eq!(fs::read_to_string(a.join("target").join(path)).unwrap(), "before after");
        }
        assert_eq!(fs::read_to_string(a.join("target/relative.log")).unwrap(), "external");
        fs::create_dir(f.dir.join("future")).unwrap();
        fs::write(f.dir.join("future/out.log"), "created later").unwrap();
        assert_eq!(fs::read_to_string(a.join("target/later.log")).unwrap(), "created later");
        assert_eq!(fs::read_to_string(a.join("target/flycheck0/relative.log")).unwrap(), "external");
        assert!(f.git(&a, &["status", "--porcelain"]).is_empty());
        assert!(
            !fs::read_dir(a.join("target"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains("cargo-pool-saved")),
            "a retained directory must not leave a conflict copy behind"
        );
        f.pool(&a, &f.roots[..1], &["detach"]);
        f.git(&f.repo, &["worktree", "remove", "--force", a.to_str().unwrap()]);
        let b = f.worktree("b");
        f.pool(&b, &f.roots[..1], &["attach", "--no-seed"]);
        let out = b.join("target/debug/build/example/out");
        assert_eq!(fs::read_to_string(out.join("generated.txt")).unwrap(), "payload");
        assert_eq!(fs::read_to_string(out.join("external.txt")).unwrap(), "external");
    }
}

#[test]
fn disk_pressure_can_evict_the_slot_that_attach_would_reuse() {
    for abandoned in [false, true] {
        let f = Fixture::exclusive();
        let a = f.worktree("a");
        f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
        fs::write(a.join("target/artifact"), vec![1; 4 << 20]).unwrap();
        if abandoned {
            let target = fs::read_link(a.join("target")).unwrap();
            let slot = target.parent().unwrap();
            fs::create_dir(slot.join("target.adopting")).unwrap();
            fs::rename(target.join("artifact"), slot.join("target.adopting/artifact")).unwrap();
            let meta = slot.join("slot.json");
            let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
            json["lease"]["pending"] = true.into();
            json["lease"]["acquired_at"] = 0.into();
            json["adoption"] = "copying".into();
            fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
            f.git(&f.repo, &["worktree", "remove", "--force", a.to_str().unwrap()]);
        } else {
            f.pool(&a, &f.roots[..1], &["detach"]);
        }
        let path = std::ffi::CString::new(f.roots[0].as_os_str().as_encoded_bytes()).unwrap();
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut st) }, 0);
        let used = (st.f_blocks - st.f_bfree) * st.f_frsize;
        let avail = st.f_bavail * st.f_frsize;
        let limit = 100.0 * (used - (1 << 20)) as f64 / (used + avail) as f64;
        let b = f.worktree("b");
        success(
            f.command(env!("CARGO_BIN_EXE_cargo-pool"), &b)
                .env("CARGO_POOL_DIR", &f.roots[0])
                .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
                .args(["attach", "--no-seed"])
                .output()
                .unwrap(),
        );
        assert!(fs::read_link(b.join("target")).is_ok());
    }
}

#[test]
fn seeding_never_evicts_a_held_slot() {
    let f = Fixture::exclusive();
    let a = f.worktree("a");
    let b = f.worktree("b");
    let c = f.worktree("c");
    for wt in [&a, &c] {
        f.pool(wt, &f.roots[..1], &["attach", "--no-seed"]);
        fs::write(wt.join("target/artifact"), vec![1; 8 << 20]).unwrap();
    }
    let held = fs::read_link(c.join("target")).unwrap();
    f.pool(&b, &f.roots[..1], &["attach"]);
    let path = std::ffi::CString::new(f.roots[0].as_os_str().as_encoded_bytes()).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut st) }, 0);
    let used = (st.f_blocks - st.f_bfree) * st.f_frsize;
    let avail = st.f_bavail * st.f_frsize;
    // Room for half a copy: it would fit only by deleting another worktree's slot.
    let limit = 100.0 * (used + (4 << 20)) as f64 / (used + avail) as f64;
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &b)
            .env("CARGO_POOL_DIRS", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
            .args(["/bin/true", "-vV"])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_link(c.join("target")).unwrap(), held);
    assert!(held.join("artifact").exists());
    let target = fs::read_link(b.join("target")).unwrap();
    assert!(target.is_dir() && !target.join("artifact").exists(), "the slot starts empty");
    let seed = events(&target).into_iter().find(|e| e["event"] == "seed").unwrap();
    assert_eq!(seed["bytes"], serde_json::Value::Null);
    assert_eq!(seed["no_room"], 2, "both candidates were passed over for room: {seed}");
}

#[test]
fn seeding_trims_incremental_caches_of_held_slots() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    let a = f.worktree("a");
    let b = f.worktree("b");
    let c = f.worktree("c");
    for wt in [&a, &c] {
        f.pool(wt, roots, &["attach", "--no-seed"]);
        fs::write(wt.join("target/artifact"), vec![1; 8 << 20]).unwrap();
    }
    fs::create_dir_all(c.join("target/debug/.fingerprint")).unwrap();
    fs::create_dir_all(c.join("target/debug/incremental/example-0123")).unwrap();
    fs::write(c.join("target/debug/incremental/example-0123/cache"), vec![2; 16 << 20]).unwrap();
    let held = fs::read_link(c.join("target")).unwrap();
    f.pool(&b, roots, &["attach"]);
    // Room for half a copy: it fits once c's incremental caches are gone, whichever slot is copied.
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &b)
            .env("CARGO_POOL_DIRS", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit_with_room(&f.roots[0], 4 << 20).to_string())
            .args(["/bin/true", "-vV"])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_link(c.join("target")).unwrap(), held);
    assert!(held.join("artifact").exists() && held.join("debug/.fingerprint").exists());
    assert_eq!(fs::read_dir(held.join("debug/incremental")).unwrap().count(), 0, "the held slot's caches made room");
    let target = fs::read_link(b.join("target")).unwrap();
    assert!(target.join("artifact").exists(), "the slot is seeded");
    let trim = events(&target).into_iter().find(|e| e["event"] == "trim").unwrap();
    assert!(trim["bytes"].as_u64().unwrap() >= 16 << 20);
}

#[test]
fn pressure_trims_incremental_caches_before_deleting_slots() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    f.pool(&b, roots, &["attach", "--no-seed"]);
    fs::create_dir_all(a.join("target/debug/.fingerprint")).unwrap();
    fs::create_dir_all(a.join("target/debug/incremental/example-0123")).unwrap();
    fs::write(a.join("target/debug/incremental/example-0123/cache"), vec![2; 16 << 20]).unwrap();
    let held = fs::read_link(a.join("target")).unwrap();
    let cache = held.join("debug/incremental");
    let dated = fs::metadata(&cache).unwrap().modified().unwrap();
    let free = fs::read_link(b.join("target")).unwrap();
    fs::write(free.join("artifact"), vec![1; 4 << 20]).unwrap();
    f.pool(&b, roots, &["detach"]);
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit_with_room(&f.roots[0], -(8 << 20)).to_string())
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 0, "incremental caches go first");
    assert_eq!(fs::metadata(&cache).unwrap().modified().unwrap(), dated, "the cache still dates the last compile");
    assert!(held.join("debug/.fingerprint").exists() && fs::read_link(a.join("target")).unwrap() == held);
    assert!(free.join("artifact").exists(), "no slot is deleted while caches can make room");
}

#[test]
fn pressure_never_empties_a_cache_outside_the_slot() {
    let f = Fixture::exclusive();
    let a = f.worktree("a");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let shared = f.dir.join("shared-cache");
    fs::create_dir_all(shared.join("example-0123")).unwrap();
    fs::write(shared.join("example-0123/cache"), vec![2; 4 << 20]).unwrap();
    fs::create_dir_all(a.join("target/debug/.fingerprint")).unwrap();
    std::os::unix::fs::symlink(&shared, a.join("target/debug/incremental")).unwrap();
    fs::write(a.join("target/artifact"), vec![1; 4 << 20]).unwrap();
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit_with_room(&f.roots[0], -(2 << 20)).to_string())
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert!(shared.join("example-0123/cache").exists(), "a symlinked cache isn't the slot's to empty");
}

#[test]
fn eviction_dates_slots_by_their_last_compile() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    let now = SystemTime::now();
    let ago = |secs| now - std::time::Duration::from_secs(secs);
    let worktrees = [f.worktree("x"), f.worktree("y")];
    for wt in &worktrees {
        f.pool(wt, roots, &["attach", "--no-seed"]);
    }
    let mut targets = vec![];
    for (wt, deps_age) in worktrees.iter().zip([100, 1000]) {
        let target = fs::read_link(wt.join("target")).unwrap();
        fs::write(target.join("artifact"), vec![1; 4 << 20]).unwrap();
        f.pool(wt, roots, &["detach"]);
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::File::open(target.join("debug/deps")).unwrap().set_modified(ago(deps_age)).unwrap();
        let meta = target.parent().unwrap().join("slot.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        json["last_used"] = 0.into();
        fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
        targets.push(target);
    }
    // y's output dirs look older, but the rustc wrapper last compiled into it after x.
    let marker = fs::File::create(targets[1].parent().unwrap().join("last-compile")).unwrap();
    marker.set_modified(ago(10)).unwrap();
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &f.repo)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit_with_room(&f.roots[0], -(2 << 20)).to_string())
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert!(!targets[0].exists(), "x was compiled into longest ago");
    assert!(targets[1].exists());
}

#[test]
fn adoption_capacity_excludes_strays_kept_on_the_source_filesystem() {
    let mut f = Fixture::exclusive();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "cargo output").unwrap();
    fs::write(a.join("target/tests.log"), vec![1; 32 << 20]).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c"/dev/shm".as_ptr(), &mut st) }, 0);
    let used = (st.f_blocks - st.f_bfree) * st.f_frsize;
    let avail = st.f_bavail * st.f_frsize;
    let limit = 100.0 * (used + (16 << 20)) as f64 / (used + avail) as f64;
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
            .arg("attach")
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read(a.join("target/tests.log")).unwrap(), vec![1; 32 << 20]);
}

#[test]
fn recovers_a_linked_pending_lease() {
    let f = Fixture::new();
    let a = f.worktree("a");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    let meta = target.parent().unwrap().join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    fs::write(&meta, serde_json::to_vec(&json).unwrap()).unwrap();
    f.pool(&a, &f.roots[..1], &["attach"]);
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    assert_eq!(json["lease"]["pending"], false);
}

#[test]
fn age_gc_cannot_delete_an_adoption_that_exceeds_the_pending_timeout() {
    let f = Fixture::new();
    let a = f.worktree("a");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    fs::remove_file(a.join("target")).unwrap();
    let dir = target.parent().unwrap();
    let lock = fs::File::create(dir.join("seed.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let meta = dir.join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    json["lease"]["acquired_at"] = 0.into();
    fs::write(&meta, serde_json::to_vec(&json).unwrap()).unwrap();
    f.pool(&a, &f.roots[..1], &["gc", "--max-age-days", "0"]);
    assert!(target.exists());
}

#[test]
fn adoption_retry_removes_abandoned_copy_before_checking_capacity() {
    use std::os::unix::fs::PermissionsExt;
    for (ready, staged, removed) in
        [(false, true, false), (true, true, false), (true, false, false), (false, true, true)]
    {
        let mut f = Fixture::exclusive();
        if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
            return;
        }
        f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
        let a = f.worktree("a");
        fs::create_dir_all(a.join("target/debug/deps")).unwrap();
        fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
        fs::write(a.join("target/debug/deps/artifact"), vec![1; 1 << 20]).unwrap();
        fs::write(a.join("target/tests.log"), "keep log").unwrap();
        let bin = f.dir.join("bin");
        fs::create_dir(&bin).unwrap();
        let script = if ready {
            "#!/bin/sh\nif [ \"$1\" = \"-as\" ]; then exit 1; fi\nexec /bin/cp \"$@\"\n"
        } else {
            "#!/bin/sh\nexit 1\n"
        };
        fs::write(bin.join("cp"), script).unwrap();
        fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
                .unwrap();
        let failed = f
            .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("PATH", path)
            .arg("attach")
            .output()
            .unwrap();
        assert!(!failed.status.success());
        let pool = fs::read_dir(&f.roots[0]).unwrap().next().unwrap().unwrap().path();
        let target = pool.join("slots/0/target");
        let scratch = target.parent().unwrap().join("target.adopting");
        if staged {
            if ready {
                fs::rename(&target, &scratch).unwrap();
                fs::create_dir(&target).unwrap();
            } else {
                fs::create_dir(&scratch).unwrap();
                fs::write(scratch.join("incomplete"), vec![2; 8 << 20]).unwrap();
            }
        }
        if removed {
            fs::remove_dir_all(a.join("target")).unwrap();
        }
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::statvfs(c"/dev/shm".as_ptr(), &mut st) }, 0);
        let used = (st.f_blocks - st.f_bfree) * st.f_frsize;
        let avail = st.f_bavail * st.f_frsize;
        let budget = if ready { used + (512 << 10) } else { used - (8 << 20) + (3 << 20) };
        let limit = 100.0 * budget as f64 / (used + avail) as f64;
        success(
            f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
                .env("CARGO_POOL_DIR", &f.roots[0])
                .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
                .arg("attach")
                .output()
                .unwrap(),
        );
        assert_eq!(fs::read_link(a.join("target")).unwrap(), target);
        assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "keep log");
        assert!(!scratch.exists());
        if removed {
            assert!(!a.join("target/debug/deps/artifact").exists());
            continue;
        }
        assert_eq!(fs::read(a.join("target/debug/deps/artifact")).unwrap(), vec![1; 1 << 20]);
        assert!(
            !fs::read_dir(target.join("debug/deps"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains("cargo-pool-saved"))
        );
    }
}

#[test]
fn adoption_retry_keeps_builds_after_a_completed_copy() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "old build").unwrap();
    fs::write(a.join("target/tests.log"), "keep log").unwrap();
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("cp"), "#!/bin/sh\nif [ \"$1\" = \"-as\" ]; then exit 1; fi\nexec /bin/cp \"$@\"\n").unwrap();
    fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("PATH", path)
        .arg("attach")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "keep log");
    let b = f.worktree("b");
    f.pool(&b, &f.roots[..1], &["attach"]);
    f.pool(&b, &f.roots[..1], &["/bin/true", "-vV"]);
    assert!(!b.join("target/debug/deps/artifact").exists(), "unfinished adoption is not a seed source");
    fs::write(a.join("target/debug/deps/artifact"), "new build").unwrap();
    fs::write(a.join("target/debug/deps/new-artifact"), "added build").unwrap();
    f.pool(&a, &f.roots[..1], &["attach"]);
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "new build");
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/new-artifact")).unwrap(), "added build");
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "keep log");
}

#[test]
fn adoption_retry_keeps_the_complete_copy_after_interrupted_cleanup() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    for name in ["artifact-a", "artifact-b"] {
        fs::write(a.join("target/debug/deps").join(name), name).unwrap();
    }
    let shim = f.dir.join("interrupt.c");
    fs::write(
        &shim,
        r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int unlinkat(int fd, const char *path, int flags) {
    int (*real_unlinkat)(int, const char *, int) = dlsym(RTLD_NEXT, "unlinkat");
    char proc[128], parent[4096];
    snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
    ssize_t n = readlink(proc, parent, sizeof(parent)-1);
    if (n >= 0) parent[n] = 0;
    int result = real_unlinkat(fd, path, flags);
    const char *root = getenv("CARGO_POOL_TEST_SOURCE");
    if (result == 0 && n >= 0 && root && strncmp(parent, root, strlen(root)) == 0 && strcmp(path, "artifact-a") == 0)
        kill(getpid(), SIGKILL);
    return result;
}
"#,
    )
    .unwrap();
    let lib = f.dir.join("interrupt.so");
    success(f.command("cc", &a).args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(&shim).arg("-ldl").output().unwrap());
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("LD_PRELOAD", &lib)
        .env("CARGO_POOL_TEST_SOURCE", a.join("target"))
        .arg("attach")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let detach = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .arg("detach")
        .output()
        .unwrap();
    assert!(!detach.status.success(), "cleanup must finish before releasing the lease");

    f.pool(&a, &f.roots[..1], &["attach"]);
    for name in ["artifact-a", "artifact-b"] {
        assert_eq!(fs::read_to_string(a.join("target/debug/deps").join(name)).unwrap(), name);
    }
}

#[test]
fn adoption_preserves_a_new_profile_built_during_the_copy() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    let cargo = success(Command::new("rustup").args(["which", "cargo"]).output().unwrap());
    let rustc = success(Command::new("rustup").args(["which", "rustc"]).output().unwrap());
    success(
        f.command(cargo.trim(), &a).env("RUSTC", rustc.trim()).env("RUSTC_WRAPPER", "").arg("build").output().unwrap(),
    );
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("cp"), "#!/bin/sh\n/bin/cp \"$@\" || exit $?\n\"$TEST_CARGO\" build --release --offline\n")
        .unwrap();
    fs::set_permissions(bin.join("cp"), fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let output = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("PATH", path)
        .env("TEST_CARGO", cargo.trim())
        .env("RUSTC", rustc.trim())
        .env("RUSTC_WRAPPER", "")
        .arg("attach")
        .output()
        .unwrap();
    assert!(a.join("target/release/example").exists(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(!output.status.success(), "the stale copy must not replace the new profile");
    assert!(fs::symlink_metadata(a.join("target")).unwrap().is_dir());
    f.pool(&a, &f.roots[..1], &["attach"]);
    assert!(a.join("target/debug/example").exists());
    assert!(a.join("target/release/example").exists());
}

#[test]
fn zero_copy_deferred_attachment_works_above_the_disk_limit() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach", "--from-hook"]);
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", "0")
            .args(["/bin/true", "-vV"])
            .output()
            .unwrap(),
    );
    assert!(fs::read_link(a.join("target")).is_ok());
}

#[test]
fn cargo_retries_a_failed_deferred_probe_without_caching_its_failure() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    f.pool(&a, roots, &["attach", "--from-hook"]);
    fs::write(a.join("target/tests.log"), "keep this log").unwrap();
    let blocked = f.dir.join("blocked");
    fs::write(&blocked, "not a directory").unwrap();
    let cargo = success(Command::new("rustup").args(["which", "cargo"]).output().unwrap());
    let rustc = success(Command::new("rustup").args(["which", "rustc"]).output().unwrap());
    let build = |root: &Path| {
        f.command(cargo.trim(), &a)
            .env("RUSTC", rustc.trim())
            .env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_cargo-pool"))
            .env("CARGO_POOL_DIR", root)
            .args(["build", "--offline"])
            .output()
            .unwrap()
    };
    assert!(!build(&blocked).status.success());
    success(build(&f.roots[0]));
    assert!(fs::read_link(a.join("target")).is_ok());
    assert_eq!(fs::read_to_string(a.join("target/tests.log")).unwrap(), "keep this log");
}

#[test]
fn adoption_recovers_without_atomic_exchange_support() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "warm").unwrap();
    let shim = f.dir.join("rename.c");
    fs::write(
        &shim,
        r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>
int renameat2(int a, const char *b, int c, const char *d, unsigned int flags) {
    errno = EINVAL;
    return -1;
}
int symlink(const char *from, const char *to) {
    const char *target = getenv("CARGO_POOL_TEST_TARGET");
    if (target && strcmp(to, target) == 0) _exit(70);
    const char *publishing = getenv("CARGO_POOL_TEST_PUBLISH");
    if (publishing && strcmp(to, publishing) == 0) {
        int fd = open(getenv("CARGO_POOL_TEST_LOCK"), O_WRONLY);
        if (fd < 0) _exit(72);
        if (flock(fd, LOCK_EX | LOCK_NB) == 0) _exit(71);
        close(fd);
    }
    int (*real_symlink)(const char *, const char *) = dlsym(RTLD_NEXT, "symlink");
    return real_symlink(from, to);
}
"#,
    )
    .unwrap();
    let lib = f.dir.join("rename.so");
    success(f.command("cc", &a).args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(&shim).arg("-ldl").output().unwrap());
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("LD_PRELOAD", &lib)
        .env("CARGO_POOL_TEST_TARGET", a.join("target"))
        .arg("attach")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(70), "{}", String::from_utf8_lossy(&failed.stderr));
    let anchors = f.repo.join(".git/cargo-pool-locks");
    let anchor = fs::read_dir(anchors).unwrap().next().unwrap().unwrap().path();
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("LD_PRELOAD", &lib)
            .env("CARGO_POOL_TEST_PUBLISH", a.join("target"))
            .env("CARGO_POOL_TEST_LOCK", anchor)
            .arg("attach")
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_to_string(a.join("target/debug/deps/artifact")).unwrap(), "warm");
    let saved = a.join("target.cargo-pool-files");
    assert!(!fs::read_dir(saved).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "attaching")));
}

#[test]
fn linked_pending_attach_finishes_preparing_the_reused_slot() {
    let f = Fixture::new();
    let a = f.worktree("a");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    let unit = target.join("debug/.fingerprint/example-1234");
    fs::create_dir_all(&unit).unwrap();
    let foreign_git = f.repo.join(".git/HEAD");
    fs::write(unit.join("dep-bin-example"), foreign_git.as_os_str().as_encoded_bytes()).unwrap();
    let meta = target.parent().unwrap().join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
    f.pool(&a, &f.roots[..1], &["attach"]);
    assert!(!unit.exists(), "recovery must invalidate the previous worktree's git inputs");
}

#[test]
fn failed_preparation_leaves_the_attachment_pending_for_retry() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let a = f.worktree("a");
    let bin = f.dir.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("git"), "#!/bin/sh\ncase \"$*\" in *'rev-parse --path-format=absolute --git-dir') exit 1;; esac\nexec /usr/bin/git \"$@\"\n").unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let failed = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .env("PATH", path)
        .args(["attach", "--no-seed"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let target = fs::read_link(a.join("target")).unwrap();
    let meta = target.parent().unwrap().join("slot.json");
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    assert_eq!(json["lease"]["pending"], true);
    f.pool(&a, &f.roots[..1], &["attach"]);
    let json: serde_json::Value = serde_json::from_slice(&fs::read(meta).unwrap()).unwrap();
    assert_eq!(json["lease"]["pending"], false);
}

#[test]
fn pending_recovery_releases_the_pool_lock_while_waiting_for_cargo() {
    let f = Fixture::new();
    let a = f.worktree("a");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    fs::create_dir_all(target.join("debug")).unwrap();
    let build = fs::File::create(target.join("debug/.cargo-lock")).unwrap();
    assert_eq!(unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_EX) }, 0);
    let meta = target.parent().unwrap().join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
    let marker = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim()).join("cargo-pool-attach");
    fs::write(marker, "").unwrap();
    let mut probe = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
        .env("CARGO_POOL_DIR", &f.roots[0])
        .args(["/bin/true", "-vV"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let waiting = probe.try_wait().unwrap().is_none();
    let pool = fs::File::open(target.ancestors().nth(3).unwrap().join(".lock")).unwrap();
    let pool_available = unsafe { libc::flock(pool.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    assert_eq!(unsafe { libc::flock(pool.as_raw_fd(), libc::LOCK_UN) }, 0);
    assert_eq!(unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_UN) }, 0);
    success(probe.wait_with_output().unwrap());
    assert!(waiting);
    assert!(pool_available, "waiting for this worktree's build must not block other worktrees' attachments");
}

#[test]
fn main_and_similarly_named_worktrees_invalidate_foreign_git_inputs() {
    for main in [false, true] {
        let f = Fixture::new();
        let source = f.worktree("wt1");
        f.pool(&source, &f.roots[..1], &["attach", "--no-seed"]);
        let target = fs::read_link(source.join("target")).unwrap();
        let unit = target.join("debug/.fingerprint/example-1234");
        fs::create_dir_all(&unit).unwrap();
        let foreign = f.repo.join(".git/worktrees/wt1/HEAD");
        fs::write(unit.join("dep-bin-example"), foreign.as_os_str().as_encoded_bytes()).unwrap();
        f.pool(&source, &f.roots[..1], &["detach"]);
        let dest = if main { f.repo.clone() } else { f.worktree("wt") };
        f.pool(&dest, &f.roots[..1], &["attach", "--no-seed"]);
        assert!(!unit.exists(), "main and wt must not keep a fingerprint tracking wt1's HEAD");
    }
}

#[test]
fn backdate_permission_errors_do_not_block_a_warm_attachment() {
    let f = Fixture::new();
    let a = f.worktree("a");
    fs::File::open(a.join("src/main.rs")).unwrap().set_modified(UNIX_EPOCH).unwrap();
    fs::create_dir_all(a.join("target/debug")).unwrap();
    fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    f.pool(&a, &f.roots[..1], &["detach"]);
    let b = f.worktree("b");
    let shim = f.dir.join("timestamps.c");
    fs::write(&shim, "#include <errno.h>\n#include <sys/stat.h>\nint futimens(int fd, const struct timespec times[2]) { errno = EPERM; return -1; }\n").unwrap();
    let lib = f.dir.join("timestamps.so");
    success(f.command("cc", &b).args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(&shim).output().unwrap());
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &b)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("LD_PRELOAD", lib)
            .args(["attach", "--no-seed"])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_link(b.join("target")).unwrap(), target);
    let meta: serde_json::Value =
        serde_json::from_slice(&fs::read(target.parent().unwrap().join("slot.json")).unwrap()).unwrap();
    assert_eq!(meta["lease"]["pending"], false);
}

#[test]
fn pressure_can_evict_adopted_slots_after_the_repository_disappears() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    fs::create_dir_all(f.repo.join("target/debug/deps")).unwrap();
    fs::write(f.repo.join("target/debug/.cargo-lock"), "").unwrap();
    fs::write(f.repo.join("target/debug/deps/artifact"), "warm").unwrap();
    f.pool(&f.repo, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(f.repo.join("target")).unwrap();
    fs::remove_dir_all(&f.repo).unwrap();
    f.git(&f.dir, &["init", "-q"]);
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &f.dir)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", "0")
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert!(!target.exists(), "a deleted repository's missing lock anchor must not pin its artifacts");
}

#[test]
fn pressure_discards_abandoned_partial_copies_before_warm_slots() {
    let f = Fixture::exclusive();
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    f.pool(&b, &f.roots[..1], &["attach", "--no-seed"]);
    let target = fs::read_link(a.join("target")).unwrap();
    let warm = fs::read_link(b.join("target")).unwrap();
    fs::write(warm.join("artifact"), vec![1; 4 << 20]).unwrap();
    f.pool(&b, &f.roots[..1], &["detach"]);
    fs::remove_file(a.join("target")).unwrap();
    fs::create_dir(a.join("target")).unwrap();
    let slot = target.parent().unwrap();
    let staged = slot.join("target.adopting");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("partial"), vec![2; 32 << 20]).unwrap();
    let meta = slot.join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    json["adoption"] = "copying".into();
    fs::write(&meta, serde_json::to_vec(&json).unwrap()).unwrap();
    let path = std::ffi::CString::new(f.roots[0].as_os_str().as_encoded_bytes()).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut st) }, 0);
    let used = (st.f_blocks - st.f_bfree) * st.f_frsize;
    let avail = st.f_bavail * st.f_frsize;
    let limit = 100.0 * (used - (16 << 20)) as f64 / (used + avail) as f64;
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &a)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit.to_string())
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert!(!staged.exists());
    assert!(warm.join("artifact").exists(), "partial copies must go before reusable artifacts");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("partial"), "leftover").unwrap();
    json["lease"]["acquired_at"] = 0.into();
    fs::write(meta, serde_json::to_vec(&json).unwrap()).unwrap();
    f.git(&f.repo, &["worktree", "remove", "--force", a.to_str().unwrap()]);
    f.pool(&f.repo, &f.roots[..1], &["gc"]);
    assert!(!staged.exists(), "released slots must not retain partial copies");
}

#[test]
fn cross_device_adoption_preserves_cargo_lock_identity() {
    let mut f = Fixture::new();
    if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
        return;
    }
    f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
    let a = f.worktree("a");
    fs::create_dir_all(a.join("target/debug/deps")).unwrap();
    fs::write(a.join("target/debug/deps/artifact"), "warm").unwrap();
    let original = fs::File::create(a.join("target/debug/.cargo-lock")).unwrap();
    f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
    let pooled = fs::File::open(a.join("target/debug/.cargo-lock")).unwrap();
    let identity = |f: &fs::File| {
        let m = f.metadata().unwrap();
        (m.dev(), m.ino())
    };
    assert_eq!(identity(&original), identity(&pooled), "waiting and newly arriving Cargo commands need the same lock");
    assert_eq!(unsafe { libc::flock(original.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    assert_eq!(unsafe { libc::flock(pooled.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, -1);
    assert_eq!(unsafe { libc::flock(original.as_raw_fd(), libc::LOCK_UN) }, 0);
    let seeded = f.worktree("seeded");
    f.pool(&seeded, &f.roots[..1], &["attach"]);
    f.pool(&seeded, &f.roots[..1], &["/bin/true", "-vV"]);
    assert_eq!(fs::read_to_string(seeded.join("target/debug/deps/artifact")).unwrap(), "warm");
    let independent = fs::File::create(seeded.join("target/debug/.cargo-lock")).unwrap();
    assert_ne!(identity(&original), identity(&independent), "seeded slots must have independent locks");
    drop(original);
    drop(pooled);
    f.pool(&a, &f.roots[..1], &["detach"]);
    f.git(&f.repo, &["worktree", "remove", "--force", a.to_str().unwrap()]);
    let b = f.worktree("b");
    f.pool(&b, &f.roots[..1], &["attach", "--no-seed"]);
    let lock = fs::File::create(b.join("target/debug/.cargo-lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    assert_eq!(fs::read_to_string(b.join("target/debug/deps/artifact")).unwrap(), "warm");
}

#[test]
fn reused_and_seeded_slots_do_not_inherit_another_worktrees_log_links() {
    use std::io::Write;
    for (cross_device, seed) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut f = Fixture::new();
        if cross_device {
            if !fs::metadata("/dev/shm").is_ok_and(|m| m.dev() != fs::metadata(&f.dir).unwrap().dev()) {
                continue;
            }
            f.roots[0] = Path::new("/dev/shm").join(f.dir.file_name().unwrap());
        }
        let a = f.worktree("a");
        fs::create_dir_all(a.join("target/debug/deps")).unwrap();
        fs::create_dir_all(a.join("target/flycheck0")).unwrap();
        fs::write(a.join("target/debug/.cargo-lock"), "").unwrap();
        fs::write(a.join("target/debug/deps/generated.log"), "generated artifact").unwrap();
        let paths = ["results.txt", "debug/deps/results.txt", "flycheck0/stdout"];
        let mut logs: Vec<_> = paths
            .iter()
            .map(|p| {
                let mut log = fs::File::create(a.join("target").join(p)).unwrap();
                log.write_all(b"A's output").unwrap();
                log
            })
            .collect();
        f.pool(&a, &f.roots[..1], &["attach", "--no-seed"]);
        let backing: Vec<_> = paths.iter().map(|p| fs::canonicalize(a.join("target").join(p)).unwrap()).collect();
        if !seed {
            f.pool(&a, &f.roots[..1], &["detach"]);
        }
        let b = f.worktree("b");
        f.pool(&b, &f.roots[..1], &["attach"]);
        f.pool(&b, &f.roots[..1], &["/bin/true", "-vV"]);
        assert_eq!(fs::read_to_string(b.join("target/debug/deps/generated.log")).unwrap(), "generated artifact");
        for ((path, original), log) in paths.iter().zip(&backing).zip(&mut logs) {
            let to = b.join("target").join(path);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::write(&to, "B's output").unwrap();
            log.write_all(b" after").unwrap();
            assert_eq!(fs::read_to_string(original).unwrap(), "A's output after");
        }
        f.git(&f.repo, &["worktree", "remove", "--force", a.to_str().unwrap()]);
        for path in paths {
            fs::write(b.join("target").join(path), "still writable").unwrap();
        }
    }
}

#[test]
fn job_slots_cap_concurrent_compilers_across_cargo_invocations() {
    let f = Fixture::new();
    let compiler = f.dir.join("fake-rustc");
    // Leaves a daemon behind, like an sccache client starting its server: it mustn't keep the slot.
    let script = "#!/bin/sh\nsleep 10 >/dev/null 2>&1 &\necho \"start $(date +%s%N)\" >> \"$1\"\nsleep 0.3\necho \"end $(date +%s%N)\" >> \"$1\"\n";
    fs::write(&compiler, script).unwrap();
    fs::set_permissions(&compiler, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let log = f.dir.join("compiles");
    let started = std::time::Instant::now();
    let compiles: Vec<_> = (0..3)
        .map(|_| {
            f.command(env!("CARGO_BIN_EXE_cargo-pool"), &f.repo)
                .env("CARGO_POOL_JOBS", "1")
                .arg(&compiler)
                .arg(&log)
                .args(["--out-dir", "."])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in compiles {
        assert!(c.wait().unwrap().success());
    }
    assert!(started.elapsed().as_secs() < 5, "a daemon kept the slot");
    let log = fs::read_to_string(&log).unwrap();
    let events: Vec<_> = log.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(events, ["start", "end", "start", "end", "start", "end"]);
}

#[test]
fn compiles_nested_in_a_slot_holder_do_not_wait_for_a_slot() {
    let f = Fixture::new();
    let compiler = f.dir.join("fake-rustc");
    // Like a proc macro building a crate: compiles again through the wrapper before exiting.
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = outer ]; then \"{}\" \"$0\" inner --out-dir . || exit 1; fi\nexit 0\n",
        env!("CARGO_BIN_EXE_cargo-pool")
    );
    fs::write(&compiler, script).unwrap();
    fs::set_permissions(&compiler, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut outer = f
        .command(env!("CARGO_BIN_EXE_cargo-pool"), &f.repo)
        .env("CARGO_POOL_JOBS", "1")
        .args([compiler.as_os_str(), "outer".as_ref(), "--out-dir".as_ref(), ".".as_ref()])
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while outer.try_wait().unwrap().is_none() {
        if started.elapsed().as_secs() >= 5 {
            outer.kill().unwrap();
            panic!("the nested compile waited for the slot its parent holds");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(outer.wait().unwrap().success());
}

#[test]
fn monorepo_workspaces_one_level_down_each_get_their_own_pool() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.git(&f.repo, &["rm", "-rq", "Cargo.toml", "src"]);
    for ws in ["alpha", "beta"] {
        fs::create_dir_all(f.repo.join(ws).join("src")).unwrap();
        fs::write(f.repo.join(ws).join("Cargo.toml"), format!("[package]\nname = \"{ws}\"\nversion = \"0.1.0\"\n")).unwrap();
        fs::write(f.repo.join(ws).join("src/main.rs"), "fn main() {}\n").unwrap();
    }
    fs::create_dir_all(f.repo.join("docs")).unwrap();
    fs::write(f.repo.join("docs/README.md"), "no cargo here\n").unwrap();
    f.git(&f.repo, &["add", "."]);
    f.git(&f.repo, &["commit", "-qm", "monorepo"]);
    f.pool(&f.repo, roots, &["install-wrapper"]);

    let a = f.worktree("a");
    let head = f.git(&a, &["rev-parse", "HEAD"]);
    f.pool(&a, roots, &["post-checkout", "0000000000000000000000000000000000000000", head.trim(), "1"]);
    let git_dir = PathBuf::from(f.git(&a, &["rev-parse", "--absolute-git-dir"]).trim());
    for ws in ["alpha", "beta"] {
        assert!(fs::symlink_metadata(a.join(ws).join("target")).unwrap().is_dir(), "the hook defers every workspace");
        assert!(git_dir.join(format!("cargo-pool-attach-{ws}")).exists());
    }
    assert!(!a.join("target").exists() && !a.join("docs/target").exists());

    // The first cargo command in one workspace leases its slot only.
    f.pool(&a.join("alpha/src"), roots, &["/bin/true", "-vV"]);
    let alpha = fs::read_link(a.join("alpha/target")).unwrap();
    assert!(fs::symlink_metadata(a.join("beta/target")).unwrap().is_dir());
    fs::write(alpha.join("artifact"), "alpha").unwrap();
    f.pool(&a, roots, &["attach", "--no-seed"]);
    let beta = fs::read_link(a.join("beta/target")).unwrap();
    assert!(f.git(&a, &["status", "--porcelain"]).is_empty(), "the links are excluded from git");
    let pool = |t: &Path| t.parent().unwrap().parent().unwrap().parent().unwrap().to_path_buf();
    assert_ne!(pool(&alpha), pool(&beta), "workspaces of one repository have separate pools");
    let status = f.pool(&a, roots, &["status"]);
    assert!(status.contains(pool(&alpha).to_str().unwrap()) && status.contains(pool(&beta).to_str().unwrap()));
    let status = f.pool(&a.join("beta"), roots, &["status"]);
    assert!(!status.contains(pool(&alpha).to_str().unwrap()));

    // Released together; a new worktree gets each workspace's own warm slot back.
    f.pool(&a, roots, &["detach"]);
    assert!(!a.join("alpha/target").exists() && !a.join("beta/target").exists());
    let b = f.worktree("b");
    f.pool(&b, roots, &["attach"]);
    assert_eq!(fs::read_link(b.join("alpha/target")).unwrap(), alpha);
    assert_eq!(fs::read_link(b.join("beta/target")).unwrap(), beta);
    assert!(f.pool(&b, roots, &["stats"]).contains("attached   2 worktrees"));
}

fn write_fake_rustc(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let rustc = dir.join("fake-rustc");
    fs::write(&rustc, "#!/bin/sh\necho 'rustc 1.91.0 (fake)'\n").unwrap();
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
    rustc
}

#[allow(clippy::too_many_arguments)]
fn seed_external_unit(
    profile_dir: &Path,
    target_root: &Path,
    pkg: &str,
    version: &str,
    hash: &str,
    rustc: u64,
    fp: u64,
    deps: &[u64],
    payload: &[u8],
) {
    for d in [".fingerprint", "deps"] {
        fs::create_dir_all(profile_dir.join(d)).unwrap();
    }
    let fp_dir = profile_dir.join(format!(".fingerprint/{pkg}-{hash}"));
    fs::create_dir_all(&fp_dir).unwrap();
    let deps_s: Vec<String> = deps.iter().map(|d| format!("[1,\"d\",false,{d}]")).collect();
    fs::write(
        fp_dir.join(format!("lib-{pkg}.json")),
        format!("{{\"rustc\":{rustc},\"deps\":[{}],\"local\":[]}}", deps_s.join(",")),
    )
    .unwrap();
    fs::write(fp_dir.join(format!("lib-{pkg}")), format!("{:016x}", fp.swap_bytes())).unwrap();
    fs::write(profile_dir.join(format!("deps/lib{pkg}-{hash}.rlib")), payload).unwrap();
    fs::write(
        profile_dir.join(format!("deps/{pkg}-{hash}.d")),
        format!(
            "{}/deps/{pkg}-{hash}.d: /c/registry/src/index.crates.io-0123/{pkg}-{version}/src/lib.rs\n",
            target_root.display()
        ),
    )
    .unwrap();
}

#[test]
fn global_shared_cache_hydrates_across_repos_and_propagates_live() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"ext\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";

    // Repo A attaches and builds `ext` in debug.
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target_a = fs::read_link(f.repo.join("target")).unwrap();
    let slot_a = target_a.parent().unwrap().to_path_buf();
    fs::write(slot_a.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&target_a.join("debug"), &target_a, "ext", "1.0.0", "1111111111111111", 77, 1001, &[], b"debug-rlib");
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);

    let status = f.pool(&f.dir, roots, &["status", "--size"]);
    assert!(status.contains("shared dependency cache"), "status should list shared cache: {status}");
    assert!(status.contains("1 units"), "expected 1 harvested unit: {status}");

    // Completely separate Repo B with the same Cargo.lock.
    let repo_b = f.dir.join("repo-b");
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(repo_b.join("Cargo.toml"), "[package]\nname = \"other\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(repo_b.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(repo_b.join("Cargo.lock"), lock).unwrap();
    f.git(&repo_b, &["init", "-q"]);
    f.git(&repo_b, &["add", "."]);
    f.git(&repo_b, &["commit", "-qm", "init"]);

    f.pool(&repo_b, roots, &["attach"]);
    let target_b = fs::read_link(repo_b.join("target")).unwrap();
    let slot_b = target_b.parent().unwrap().to_path_buf();
    // First cargo probe triggers seed_on_first_use -> hydrate_slot.
    f.pool(&repo_b, roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert_eq!(fs::read(target_b.join("debug/deps/libext-1111111111111111.rlib")).unwrap(), b"debug-rlib");

    // Simulate Repo B having a cached probe and a valid snapshot.
    fs::write(target_b.join(".rustc_info.json"), "{}").unwrap();
    f.pool(&repo_b, roots, &["snapshot-after-build", slot_b.to_str().unwrap()]);
    let snap_before = fs::read_to_string(slot_b.join("snapshot.json")).unwrap();
    let snap_at: u64 = serde_json::from_str::<serde_json::Value>(&snap_before).unwrap()["taken_at"].as_u64().unwrap();

    // Repo A now builds `ext` in release and harvests -> invalidates Repo B's idle probe cache.
    seed_external_unit(&target_a.join("release"), &target_a, "ext", "1.0.0", "2222222222222222", 77, 1002, &[], b"release-rlib");
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);
    assert!(!target_b.join(".rustc_info.json").exists(), "harvest should invalidate idle slot's .rustc_info.json");

    // Repo B's next probe hydrates the new release unit while keeping its snapshot valid.
    f.pool(&repo_b, roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert_eq!(fs::read(target_b.join("release/deps/libext-2222222222222222.rlib")).unwrap(), b"release-rlib");
    let rel_deps_mtime = fs::metadata(target_b.join("release/deps")).unwrap().modified().unwrap()
        .duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    assert!(rel_deps_mtime < snap_at, "hydration must not invalidate existing snapshot");
    let stats_b = f.pool(&repo_b, roots, &["stats"]);
    assert!(stats_b.contains("shared     2 hydrated"), "expected 2 hydrated units in stats: {stats_b}");
}

#[test]
fn busy_seed_source_falls_back_to_global_shared_cache() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"ext\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.git(&f.repo, &["add", "Cargo.lock"]);
    f.git(&f.repo, &["commit", "-qm", "lock"]);

    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target0 = fs::read_link(f.repo.join("target")).unwrap();
    let slot0 = target0.parent().unwrap().to_path_buf();
    fs::write(slot0.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&target0.join("debug"), &target0, "ext", "1.0.0", "1111111111111111", 77, 1001, &[], b"rlib");
    f.pool(&f.repo, roots, &["snapshot-after-build", slot0.to_str().unwrap()]);

    // Lock slot 0 as busy building, then attach worktree `b` and trigger first-use seeding.
    let lock_file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(target0.join("debug/.cargo-lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

    let b = f.worktree("b");
    f.pool(&b, roots, &["attach"]);
    let target1 = fs::read_link(b.join("target")).unwrap();
    f.pool(&b, roots, &[rustc.to_str().unwrap(), "-vV"]);
    drop(lock_file);

    assert_eq!(fs::read(target1.join("debug/deps/libext-1111111111111111.rlib")).unwrap(), b"rlib");
    let stats = f.pool(&b, roots, &["stats"]);
    assert!(stats.contains("1 busy building"), "expected seed to skip busy slot: {stats}");
    assert!(stats.contains("1 hydrated"), "expected fallback hydration from shared cache: {stats}");
}

#[test]
fn multi_root_shared_generation_triggers_hydration_from_second_root() {
    let f = Fixture::new();
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                [[package]]\nname = \"b\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.git(&f.repo, &["add", "Cargo.lock"]);
    f.git(&f.repo, &["commit", "-qm", "lock"]);

    // Harvest unit `a` on root 0 and bump root 0's generation to 5.
    f.pool(&f.repo, &f.roots[..1], &["attach", "--no-seed"]);
    let t0 = fs::read_link(f.repo.join("target")).unwrap();
    let s0 = t0.parent().unwrap().to_path_buf();
    fs::write(s0.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&t0.join("debug"), &t0, "a", "1.0.0", "aaaaaaaaaaaaaaaa", 88, 2001, &[], b"crate-a");
    f.pool(&f.repo, &f.roots[..1], &["snapshot-after-build", s0.to_str().unwrap()]);
    fs::write(f.roots[0].join("shared/generation"), "5\n").unwrap();

    // Worktree `wt` sees both roots and hydrates unit `a` at combined generation 5.
    let wt = f.worktree("wt");
    f.pool(&wt, &f.roots, &["attach", "--no-seed"]);
    let t_wt = fs::read_link(wt.join("target")).unwrap();
    f.pool(&wt, &f.roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert!(t_wt.join("debug/deps/liba-aaaaaaaaaaaaaaaa.rlib").exists());

    // Harvest unit `b` on root 1 (root 1's generation goes 0 -> 1, still < 5, but sum goes 5 -> 6).
    let wt2 = f.worktree("wt2");
    f.pool(&wt2, &f.roots[1..], &["attach", "--no-seed"]);
    let t1 = fs::read_link(wt2.join("target")).unwrap();
    let s1 = t1.parent().unwrap().to_path_buf();
    fs::write(s1.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&t1.join("debug"), &t1, "b", "1.0.0", "bbbbbbbbbbbbbbbb", 88, 2002, &[], b"crate-b");
    f.pool(&wt2, &f.roots[1..], &["snapshot-after-build", s1.to_str().unwrap()]);

    // Next probe on `wt` must detect combined generation 6 and hydrate `b` from root 1.
    f.pool(&wt, &f.roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert_eq!(fs::read(t_wt.join("debug/deps/libb-bbbbbbbbbbbbbbbb.rlib")).unwrap(), b"crate-b");
}

#[test]
fn gc_age_and_disk_pressure_evict_shared_units_before_warm_slots() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"old\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                [[package]]\nname = \"fresh\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target = fs::read_link(f.repo.join("target")).unwrap();
    let slot = target.parent().unwrap().to_path_buf();
    fs::write(slot.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    let big = vec![b'x'; 2 << 20];
    seed_external_unit(&target.join("debug"), &target, "old", "1.0.0", "1111111111111111", 55, 3001, &[], &big);
    seed_external_unit(&target.join("debug"), &target, "fresh", "1.0.0", "2222222222222222", 55, 3002, &[], &big);
    f.pool(&f.repo, roots, &["snapshot-after-build", slot.to_str().unwrap()]);
    f.pool(&f.repo, roots, &["detach"]);

    let old_unit = f.roots[0].join("shared/units/reg/old-1.0.0/debug__1111111111111111__55__3001");
    let fresh_unit = f.roots[0].join("shared/units/reg/fresh-1.0.0/debug__2222222222222222__55__3002");
    assert!(old_unit.is_dir() && fresh_unit.is_dir());

    // Backdate `old_unit` by 10 days; dry-run keeps it, real gc deletes only `old_unit`.
    let ten_days_ago = SystemTime::now() - std::time::Duration::from_secs(10 * 86_400);
    fs::File::open(&old_unit).unwrap().set_modified(ten_days_ago).unwrap();
    let dry = f.pool(&f.repo, roots, &["gc", "--max-age-days", "5", "--dry-run"]);
    assert!(dry.contains("would remove 1 shared dependency units") && old_unit.exists());
    f.pool(&f.repo, roots, &["gc", "--max-age-days", "5"]);
    assert!(!old_unit.exists() && fresh_unit.exists());

    // Under disk pressure needing ~1 MiB freed, `fresh_unit` (2 MiB) is evicted before the warm slot.
    let limit = limit_with_room(&f.roots[0], -(1 << 20));
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &f.repo)
            .env("CARGO_POOL_DIRS", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", format!("{limit:.6}"))
            .args(["gc"])
            .output()
            .unwrap(),
    );
    assert!(!fresh_unit.exists(), "shared unit should be evicted under disk pressure");
    assert!(slot.exists(), "warm slot must survive when evicting shared units suffices");
}

#[test]
fn real_cargo_build_reuses_external_dependencies_across_repositories() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);

    // Create a local git dependency with a build script that generates code in OUT_DIR.
    let dep = f.dir.join("extdep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(dep.join("Cargo.toml"), "[package]\nname = \"extdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(
        dep.join("build.rs"),
        "fn main() {\n\
            let out = std::env::var(\"OUT_DIR\").unwrap();\n\
            std::fs::write(format!(\"{out}/val.rs\"), \"pub const VAL: u32 = 42;\").unwrap();\n\
            println!(\"cargo:rerun-if-changed=build.rs\");\n\
         }\n",
    )
    .unwrap();
    fs::write(dep.join("src/lib.rs"), "include!(concat!(env!(\"OUT_DIR\"), \"/val.rs\"));\n").unwrap();
    f.git(&dep, &["init", "-q"]);
    f.git(&dep, &["add", "."]);
    f.git(&dep, &["commit", "-qm", "init"]);
    let dep_url = format!("file://{}", dep.display());

    // Repo A builds `extdep` and harvests it into the global shared cache.
    fs::write(
        f.repo.join("Cargo.toml"),
        format!("[package]\nname = \"repo-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nextdep = {{ git = \"{dep_url}\" }}\n"),
    )
    .unwrap();
    fs::write(f.repo.join("src/main.rs"), "fn main() { assert_eq!(extdep::VAL, 42); }\n").unwrap();
    f.git(&f.repo, &["add", "."]);
    f.git(&f.repo, &["commit", "-qm", "dep"]);
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target_a = fs::read_link(f.repo.join("target")).unwrap();
    let slot_a = target_a.parent().unwrap().to_path_buf();

    success(
        f.command("cargo", &f.repo)
            .env("CARGO_POOL_DIRS", &f.roots[0])
            .args(["build"])
            .output()
            .unwrap(),
    );
    // Wait for any background snapshot-after-build to finish, then ensure harvest has run.
    let snap_lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot_a.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    drop(snap_lock);
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);
    assert!(f.roots[0].join("shared/units/git").is_dir(), "git dep should be harvested into shared/");

    // Brand-new Repo B depending on the exact same git dependency.
    let repo_b = f.dir.join("repo-b");
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(
        repo_b.join("Cargo.toml"),
        format!("[package]\nname = \"repo-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nextdep = {{ git = \"{dep_url}\" }}\n"),
    )
    .unwrap();
    fs::write(repo_b.join("src/main.rs"), "fn main() { assert_eq!(extdep::VAL, 42); }\n").unwrap();
    // Copy Cargo.lock so Cargo doesn't re-resolve, updating only the root package name.
    let lock = fs::read_to_string(f.repo.join("Cargo.lock")).unwrap().replace("name = \"repo-a\"", "name = \"repo-b\"");
    fs::write(repo_b.join("Cargo.lock"), lock).unwrap();
    f.git(&repo_b, &["init", "-q"]);
    f.git(&repo_b, &["add", "."]);
    f.git(&repo_b, &["commit", "-qm", "init"]);
    f.pool(&repo_b, roots, &["attach"]);
    let slot_b = fs::read_link(repo_b.join("target")).unwrap().parent().unwrap().to_path_buf();

    let out = f
        .command("cargo", &repo_b)
        .env("CARGO_POOL_DIRS", &f.roots[0])
        .args(["build", "--offline"])
        .output()
        .unwrap();
    assert!(out.status.success(), "repo-b build failed: {}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("Compiling extdep"), "extdep should be hydrated and Fresh in repo-b:\n{stderr}");
    assert!(stderr.contains("Compiling repo-b"), "expected repo-b itself to compile:\n{stderr}");
    // Wait for Repo B's background snapshot-after-build before Fixture::drop deletes the temp dir.
    let snap_lock_b = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot_b.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock_b.as_raw_fd(), libc::LOCK_EX) }, 0);
}

#[test]
fn pressure_preserves_held_active_incremental_over_inactive_and_excess_free_slots() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    let held_wt = f.worktree("held");
    let free_old = f.worktree("free-old");
    let free_new = f.worktree("free-new");
    for wt in [&held_wt, &free_old, &free_new] {
        f.pool(wt, roots, &["attach", "--no-seed"]);
    }
    let held_target = fs::read_link(held_wt.join("target")).unwrap();
    fs::create_dir_all(held_target.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(held_target.join("debug/incremental/crate-a")).unwrap();
    fs::write(held_target.join("debug/incremental/crate-a/cache"), vec![1; 8 << 20]).unwrap();
    fs::create_dir_all(held_target.join("release-with-debug/.fingerprint")).unwrap();
    fs::create_dir_all(held_target.join("release-with-debug/incremental/crate-a")).unwrap();
    fs::write(held_target.join("release-with-debug/incremental/crate-a/cache"), vec![2; 4 << 20]).unwrap();
    // Make `debug/incremental` older than `release-with-debug/incremental`, so
    // `release-with-debug` is the slot's active incremental cache.
    let older = SystemTime::now() - std::time::Duration::from_secs(3600);
    fs::File::open(held_target.join("debug/incremental")).unwrap().set_modified(older).unwrap();

    let old_target = fs::read_link(free_old.join("target")).unwrap();
    let new_target = fs::read_link(free_new.join("target")).unwrap();
    fs::write(old_target.join("artifact"), vec![3; 8 << 20]).unwrap();
    fs::write(new_target.join("artifact"), vec![4; 8 << 20]).unwrap();
    f.pool(&free_old, roots, &["detach"]);
    f.pool(&free_new, roots, &["detach"]);
    // Make `free_old` older than `free_new`.
    let old_meta = old_target.parent().unwrap().join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&old_meta).unwrap()).unwrap();
    json["last_used"] = 100.into();
    fs::write(&old_meta, serde_json::to_vec(&json).unwrap()).unwrap();

    // Need ~12 MiB freed: held inactive incremental (8 MiB) + excess free slot (8 MiB) satisfy it
    // without touching held active `release-with-debug/incremental` (4 MiB) or the newest free slot reserve.
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &held_wt)
            .env("CARGO_POOL_DIR", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", limit_with_room(&f.roots[0], -(12 << 20)).to_string())
            .arg("gc")
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_dir(held_target.join("debug/incremental")).unwrap().count(), 0, "inactive incremental goes first");
    assert!(!old_target.exists(), "excess free slot goes before held active incremental");
    assert_eq!(
        fs::read_dir(held_target.join("release-with-debug/incremental")).unwrap().count(),
        1,
        "held active incremental survives"
    );
    assert!(new_target.exists(), "newest free slot reserve survives");
}

#[test]
fn shared_cache_rejects_mismatched_svh_units_across_worktrees() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n\
                [[package]]\nname = \"dep_a\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                [[package]]\nname = \"dep_b\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
                [[package]]\nname = \"dep_c\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.git(&f.repo, &["add", "Cargo.lock"]);
    f.git(&f.repo, &["commit", "-qm", "lock"]);

    // Worktree A compiles dep_a (SVH-A) and dep_b -> harvests both as the canonical lineage.
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target_a = fs::read_link(f.repo.join("target")).unwrap();
    let slot_a = target_a.parent().unwrap().to_path_buf();
    fs::write(slot_a.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&target_a.join("debug"), &target_a, "dep_a", "1.0.0", "aaaaaaaaaaaaaaaa", 77, 1001, &[], b"svh-from-worktree-a");
    seed_external_unit(&target_a.join("debug"), &target_a, "dep_b", "1.0.0", "bbbbbbbbbbbbbbbb", 77, 1002, &[1001], b"dep-b-for-svh-a");
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);

    // Worktree B already has its own dep_a with a different SVH (SVH-B) and builds dep_c against it.
    let wt_b = f.worktree("b");
    f.pool(&wt_b, roots, &["attach", "--no-seed"]);
    let target_b = fs::read_link(wt_b.join("target")).unwrap();
    let slot_b = target_b.parent().unwrap().to_path_buf();
    fs::write(slot_b.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&target_b.join("debug"), &target_b, "dep_a", "1.0.0", "aaaaaaaaaaaaaaaa", 77, 1001, &[], b"svh-from-worktree-b");
    seed_external_unit(&target_b.join("debug"), &target_b, "dep_c", "1.0.0", "cccccccccccccccc", 77, 1003, &[1001], b"dep-c-for-svh-b");

    // Probing B must NOT hydrate dep_b (compiled for SVH-A) into a slot holding SVH-B.
    f.pool(&wt_b, roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert!(
        !target_b.join("debug/deps/libdep_b-bbbbbbbbbbbbbbbb.rlib").exists(),
        "must not hydrate dep_b compiled against a different dep_a SVH"
    );

    // Harvesting B must NOT publish dep_c (compiled for SVH-B) into shared/ where dep_a is SVH-A.
    f.pool(&wt_b, roots, &["snapshot-after-build", slot_b.to_str().unwrap()]);
    let dep_c_shared = f.roots[0].join("shared/units/reg/dep_c-1.0.0/debug__cccccccccccccccc__77__1003");
    assert!(
        !dep_c_shared.exists(),
        "must not harvest dep_c whose dep_a SVH diverges from shared/ canonical dep_a"
    );

    // Worktree C (fresh empty slot) hydrates the consistent (dep_a SVH-A, dep_b) pair cleanly.
    let wt_c = f.worktree("c");
    f.pool(&wt_c, roots, &["attach", "--no-seed"]);
    let target_c = fs::read_link(wt_c.join("target")).unwrap();
    f.pool(&wt_c, roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert_eq!(fs::read(target_c.join("debug/deps/libdep_a-aaaaaaaaaaaaaaaa.rlib")).unwrap(), b"svh-from-worktree-a");
    assert_eq!(fs::read(target_c.join("debug/deps/libdep_b-bbbbbbbbbbbbbbbb.rlib")).unwrap(), b"dep-b-for-svh-a");

    // A legacy v1 meta.json (without version=2) is ignored on hydration and replaced on harvest.
    let dep_a_meta = f.roots[0].join("shared/units/reg/dep_a-1.0.0/debug__aaaaaaaaaaaaaaaa__77__1001/meta.json");
    fs::write(
        &dep_a_meta,
        r#"{"profile":"debug","hash":"aaaaaaaaaaaaaaaa","rustc":77,"fp":1001,"deps":[]}"#,
    )
    .unwrap();
    let wt_d = f.worktree("d");
    f.pool(&wt_d, roots, &["attach", "--no-seed"]);
    let target_d = fs::read_link(wt_d.join("target")).unwrap();
    f.pool(&wt_d, roots, &[rustc.to_str().unwrap(), "-vV"]);
    assert!(
        !target_d.join("debug/deps/libdep_a-aaaaaaaaaaaaaaaa.rlib").exists(),
        "legacy v1 shared units without ABI metadata must not be hydrated"
    );
    fs::remove_file(slot_a.join("harvested-once")).unwrap();
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);
    let updated: serde_json::Value = serde_json::from_slice(&fs::read(&dep_a_meta).unwrap()).unwrap();
    assert_eq!(updated["version"], 2, "harvest should replace legacy v1 unit with v2");
}

#[test]
fn real_cargo_build_never_mixes_out_dir_svh_across_worktrees() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);

    // `extbase` includes a generated file from OUT_DIR, so its rustc SVH depends on the worktree path.
    let base = f.dir.join("extbase");
    fs::create_dir_all(base.join("src")).unwrap();
    fs::write(base.join("Cargo.toml"), "[package]\nname = \"extbase\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(
        base.join("build.rs"),
        "fn main() {\n\
            let out = std::env::var(\"OUT_DIR\").unwrap();\n\
            std::fs::write(format!(\"{out}/val.rs\"), \"pub const VAL: u32 = 7;\").unwrap();\n\
            println!(\"cargo:rerun-if-changed=build.rs\");\n\
         }\n",
    )
    .unwrap();
    fs::write(base.join("src/lib.rs"), "include!(concat!(env!(\"OUT_DIR\"), \"/val.rs\"));\n").unwrap();
    f.git(&base, &["init", "-q"]);
    f.git(&base, &["add", "."]);
    f.git(&base, &["commit", "-qm", "init"]);
    let base_url = format!("file://{}", base.display());

    // `extmid` depends on `extbase` (no build script of its own, like `bitflags` depending on `serde_core`).
    let mid = f.dir.join("extmid");
    fs::create_dir_all(mid.join("src")).unwrap();
    fs::write(
        mid.join("Cargo.toml"),
        format!("[package]\nname = \"extmid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nextbase = {{ git = \"{base_url}\" }}\n"),
    )
    .unwrap();
    fs::write(mid.join("src/lib.rs"), "pub fn val() -> u32 { extbase::VAL + 1 }\n").unwrap();
    f.git(&mid, &["init", "-q"]);
    f.git(&mid, &["add", "."]);
    f.git(&mid, &["commit", "-qm", "init"]);
    let mid_url = format!("file://{}", mid.display());

    // Repo A builds extbase + extmid and harvests both into shared/.
    fs::write(
        f.repo.join("Cargo.toml"),
        format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nextbase = {{ git = \"{base_url}\" }}\nextmid = {{ git = \"{mid_url}\" }}\n"),
    )
    .unwrap();
    fs::write(f.repo.join("src/main.rs"), "fn main() { assert_eq!(extmid::val(), 8); }\n").unwrap();
    f.git(&f.repo, &["add", "."]);
    f.git(&f.repo, &["commit", "-qm", "deps"]);

    // Worktree B builds ONLY extbase locally BEFORE Repo A harvests, giving B a worktree-B SVH for extbase.
    let wt_b = f.worktree("b");
    f.pool(&wt_b, roots, &["attach", "--no-seed"]);
    let slot_b = fs::read_link(wt_b.join("target")).unwrap().parent().unwrap().to_path_buf();
    success(f.command("cargo", &wt_b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build", "-p", "extbase"]).output().unwrap());
    let snap_b = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot_b.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_b.as_raw_fd(), libc::LOCK_EX) }, 0);
    drop(snap_b);

    // Wipe shared/ so Repo A becomes the canonical shared lineage with worktree-A's SVH.
    let _ = fs::remove_dir_all(f.roots[0].join("shared"));
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let slot_a = fs::read_link(f.repo.join("target")).unwrap().parent().unwrap().to_path_buf();
    success(f.command("cargo", &f.repo).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build"]).output().unwrap());
    let snap_a = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot_a.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_a.as_raw_fd(), libc::LOCK_EX) }, 0);
    drop(snap_a);
    f.pool(&f.repo, roots, &["snapshot-after-build", slot_a.to_str().unwrap()]);

    // Now Worktree B builds the full `app` (which needs `extmid` -> `extbase`).
    // Hydration must NOT inject Repo A's `extmid` (linked against SVH-A) next to B's `extbase` (SVH-B),
    // which previously caused `error[E0463]: can't find crate for extmid`.
    let out = f.command("cargo", &wt_b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build"]).output().unwrap();
    assert!(out.status.success(), "wt_b build hit SVH mismatch: {}", String::from_utf8_lossy(&out.stderr));
    let snap_b2 = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot_b.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_b2.as_raw_fd(), libc::LOCK_EX) }, 0);
}

#[test]
fn workspace_only_build_skips_redundant_harvest() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"ext\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target = fs::read_link(f.repo.join("target")).unwrap();
    let slot = target.parent().unwrap().to_path_buf();
    fs::write(slot.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    seed_external_unit(&target.join("debug"), &target, "ext", "1.0.0", "1111111111111111", 77, 1001, &[], b"debug-rlib");

    // First snapshot harvests `ext` and records `harvested-once`.
    f.pool(&f.repo, roots, &["snapshot-after-build", slot.to_str().unwrap()]);
    assert!(slot.join("harvested-once").exists());
    let harvests_before = events(&target).into_iter().filter(|e| e["event"] == "harvest").count();
    assert_eq!(harvests_before, 1);

    // Add another external unit manually, then simulate a workspace-only compile through the wrapper.
    seed_external_unit(&target.join("debug"), &target, "ext", "1.0.0", "2222222222222222", 77, 1002, &[], b"debug-rlib-2");
    let snap_lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    f.pool(&f.repo, roots, &["/bin/true", "--out-dir", target.join("debug/deps").to_str().unwrap(), "src/main.rs"]);
    drop(snap_lock);
    f.pool(&f.repo, roots, &["snapshot-after-build", slot.to_str().unwrap()]);
    let harvests_after_ws = events(&target).into_iter().filter(|e| e["event"] == "harvest").count();
    assert_eq!(harvests_after_ws, 1, "workspace-only compile should skip rescanning/harvesting");

    // Now simulate an external crate compile: harvest runs and publishes the new unit.
    let snap_lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    f.pool(
        &f.repo,
        roots,
        &["/bin/true", "--out-dir", target.join("debug/deps").to_str().unwrap(), "/c/registry/src/idx/ext-1.0.0/src/lib.rs"],
    );
    drop(snap_lock);
    f.pool(&f.repo, roots, &["snapshot-after-build", slot.to_str().unwrap()]);
    let harvests_after_ext = events(&target).into_iter().filter(|e| e["event"] == "harvest").count();
    assert_eq!(harvests_after_ext, 2, "external compile should trigger harvest");
}

#[test]
fn non_cow_seeds_and_hydrates_profiles_on_demand() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let target0 = fs::read_link(f.repo.join("target")).unwrap();
    let slot0 = target0.parent().unwrap().to_path_buf();

    // Build both debug and release in the main worktree so slot 0 holds both profiles.
    success(f.command("cargo", &f.repo).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build"]).output().unwrap());
    success(f.command("cargo", &f.repo).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build", "--release"]).output().unwrap());
    let snap_lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot0.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    drop(snap_lock);

    // If the test filesystem supports reflinks, full seeding is free; skip non-CoW assertion.
    let probe_src = f.dir.join("probe.src");
    let probe_dst = f.dir.join("probe.dst");
    fs::write(&probe_src, [0u8; 4096]).unwrap();
    let sf = fs::File::open(&probe_src).unwrap();
    let df = fs::File::create(&probe_dst).unwrap();
    let reflink = unsafe { libc::ioctl(df.as_raw_fd(), 0x4004_9409 as libc::Ioctl, sf.as_raw_fd()) } == 0;
    if reflink {
        return;
    }

    // Worktree B runs `cargo check` (debug): on non-CoW it seeds only `debug/`, not `release/`.
    let b = f.worktree("b");
    f.pool(&b, roots, &["attach"]);
    let target1 = fs::read_link(b.join("target")).unwrap();
    let slot1 = target1.parent().unwrap().to_path_buf();
    success(f.command("cargo", &b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["check"]).output().unwrap());
    assert!(target1.join("debug").is_dir(), "debug profile should be seeded");
    assert!(!target1.join("release").exists(), "release profile should not be copied during debug seed on non-CoW");
    assert!(slot1.join("partial-profiles").exists());

    // Wait for snapshot_after_build to clear `.rustc_info.json`, then run `cargo build --release`:
    // release should be seeded on demand before Cargo compiles.
    let snap_lock1 = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot1.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock1.as_raw_fd(), libc::LOCK_EX) }, 0);
    drop(snap_lock1);
    let out = success(f.command("cargo", &b).env("CARGO_POOL_DIRS", &f.roots[0]).args(["build", "--release"]).output().unwrap());
    let _ = out;
    assert!(target1.join("release").is_dir(), "release profile should be seeded on demand");
    let snap_lock2 = fs::OpenOptions::new().create(true).truncate(false).write(true).open(slot1.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock2.as_raw_fd(), libc::LOCK_EX) }, 0);
}

fn backdate_slot(slot_dir: &Path, age_secs: u64) {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().saturating_sub(age_secs);
    let meta = slot_dir.join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    json["last_used"] = ts.into();
    if let Some(lease) = json.get_mut("lease").and_then(|v| v.as_object_mut()) {
        lease.insert("acquired_at".into(), ts.into());
    }
    fs::write(&meta, serde_json::to_vec(&json).unwrap()).unwrap();
    let old = SystemTime::now() - std::time::Duration::from_secs(age_secs);
    if slot_dir.join("last-compile").exists() {
        fs::File::open(slot_dir.join("last-compile")).unwrap().set_modified(old).unwrap();
    }
    for rel in ["target/debug/deps", "target/debug/.fingerprint", "target/debug/incremental", "target/debug/build"] {
        let p = slot_dir.join(rel);
        if p.exists() {
            fs::File::open(&p).unwrap().set_modified(old).unwrap();
        }
    }
}

#[test]
fn gc_detach_idle_days_releases_idle_leases_and_rearms_worktree() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    f.pool(&b, roots, &["attach", "--no-seed"]);
    let target_a = fs::read_link(a.join("target")).unwrap();
    let slot_a = target_a.parent().unwrap().to_path_buf();
    let target_b = fs::read_link(b.join("target")).unwrap();
    fs::write(target_a.join("warm-artifact"), "from-a").unwrap();
    fs::write(target_b.join("warm-artifact"), "from-b").unwrap();

    // Backdate slot A to 10 days ago; keep slot B fresh.
    backdate_slot(&slot_a, 10 * 86_400);

    // Dry-run reports the detachment without mutating slot A or worktree A.
    let dry = f.pool(&f.repo, roots, &["gc", "--detach-idle-days", "5", "--dry-run"]);
    assert!(dry.contains("would detach idle slot"), "dry-run output: {dry}");
    assert_eq!(fs::read_link(a.join("target")).unwrap(), target_a);

    // Real run releases slot A back to the free pool while preserving its warm artifacts and age.
    let out = f.pool(&f.repo, roots, &["gc", "--detach-idle-days", "5"]);
    assert!(out.contains("detached idle slot"), "gc output: {out}");
    assert!(target_a.join("warm-artifact").exists(), "warm artifacts must remain in the free slot");
    let meta_a: serde_json::Value = serde_json::from_slice(&fs::read(slot_a.join("slot.json")).unwrap()).unwrap();
    assert!(meta_a["lease"].is_null(), "slot A must be free");
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(
        now_secs.saturating_sub(meta_a["last_used"].as_u64().unwrap()) >= 9 * 86_400,
        "releasing an idle lease must preserve its true last_used timestamp"
    );
    // Worktree A has an empty target/ dir and is armed for deferred re-attach; B stays attached.
    let meta_link_a = fs::symlink_metadata(a.join("target")).unwrap();
    assert!(meta_link_a.is_dir() && !meta_link_a.file_type().is_symlink());
    assert!(fs::read_dir(a.join("target")).unwrap().next().is_none());
    assert_eq!(fs::read_link(b.join("target")).unwrap(), target_b);

    // `--max-age-days 30` keeps the 10-day-old free slot warm.
    f.pool(&f.repo, roots, &["gc", "--max-age-days", "30"]);
    assert!(target_a.exists());

    // Next cargo probe in A transparently re-attaches to the warm slot with its artifacts intact.
    assert_eq!(f.pool(&a, roots, &["/bin/true", "-vV"]), "");
    assert_eq!(fs::read_link(a.join("target")).unwrap(), target_a);
    assert_eq!(fs::read_to_string(a.join("target/warm-artifact")).unwrap(), "from-a");
}

#[test]
fn idle_lease_release_skips_building_seeding_and_pending_slots() {
    let f = Fixture::new();
    let roots = &f.roots[..1];
    let building = f.worktree("building");
    let seeding = f.worktree("seeding");
    let pending = f.worktree("pending");
    let idle = f.worktree("idle");
    for wt in [&building, &seeding, &pending, &idle] {
        f.pool(wt, roots, &["attach", "--no-seed"]);
    }
    let t_building = fs::read_link(building.join("target")).unwrap();
    let t_seeding = fs::read_link(seeding.join("target")).unwrap();
    let t_pending = fs::read_link(pending.join("target")).unwrap();
    let t_idle = fs::read_link(idle.join("target")).unwrap();
    for t in [&t_building, &t_seeding, &t_pending, &t_idle] {
        backdate_slot(t.parent().unwrap(), 10 * 86_400);
    }

    // Hold cargo's build lock on `building`.
    fs::create_dir_all(t_building.join("debug")).unwrap();
    let build_lock = fs::File::create(t_building.join("debug/.cargo-lock")).unwrap();
    assert_eq!(unsafe { libc::flock(build_lock.as_raw_fd(), libc::LOCK_EX) }, 0);

    // Hold `seed.lock` on `seeding`.
    let seed_lock = fs::File::create(t_seeding.parent().unwrap().join("seed.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(seed_lock.as_raw_fd(), libc::LOCK_EX) }, 0);

    // Mark `pending` as pending attach.
    let pending_meta = t_pending.parent().unwrap().join("slot.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&pending_meta).unwrap()).unwrap();
    json["lease"]["pending"] = true.into();
    fs::write(&pending_meta, serde_json::to_vec(&json).unwrap()).unwrap();

    f.pool(&f.repo, roots, &["gc", "--detach-idle-days", "5"]);

    assert_eq!(fs::read_link(building.join("target")).unwrap(), t_building, "building slot must not be detached");
    assert_eq!(fs::read_link(seeding.join("target")).unwrap(), t_seeding, "seeding slot must not be detached");
    assert_eq!(fs::read_link(pending.join("target")).unwrap(), t_pending, "pending slot must not be detached");
    assert!(
        fs::symlink_metadata(idle.join("target")).unwrap().is_dir()
            && !fs::symlink_metadata(idle.join("target")).unwrap().file_type().is_symlink(),
        "unlocked idle slot should be detached"
    );
    drop(build_lock);
    drop(seed_lock);
}

#[test]
fn idle_lease_days_reuses_idle_slot_on_attach_and_evicts_before_shared_cache() {
    let f = Fixture::exclusive();
    let roots = &f.roots[..1];
    f.pool(&f.repo, roots, &["install-wrapper"]);

    // Part 1: with `cargo-pool.idleLeaseDays` set and no free slots, attaching a new worktree
    // reuses the idle held slot directly instead of creating/seeding a redundant slot.
    f.git(&f.repo, &["config", "cargo-pool.idleLeaseDays", "5"]);
    let a = f.worktree("a");
    let b = f.worktree("b");
    f.pool(&a, roots, &["attach", "--no-seed"]);
    let target_a = fs::read_link(a.join("target")).unwrap();
    let slot_a = target_a.parent().unwrap().to_path_buf();
    fs::write(target_a.join("warm"), "reused").unwrap();
    backdate_slot(&slot_a, 10 * 86_400);

    f.pool(&b, roots, &["attach"]);
    assert_eq!(fs::read_link(b.join("target")).unwrap(), target_a, "b should reuse idle slot a directly");
    let a_meta = fs::symlink_metadata(a.join("target")).unwrap();
    assert!(a_meta.is_dir() && !a_meta.file_type().is_symlink(), "a should be deferred-armed");
    // When `a` later builds, it transparently re-attaches.
    f.pool(&a, roots, &["/bin/true", "-vV"]);
    assert!(fs::read_link(a.join("target")).unwrap().exists());

    // Part 2: under disk pressure with `CARGO_POOL_IDLE_LEASE_DAYS=5`, excess expired idle-held
    // slots are evicted (re-arming their worktrees) before active held incremental caches and
    // before the global shared dependency cache.
    let rustc = write_fake_rustc(&f.dir);
    let lock = "version = 4\n\n[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    fs::write(f.repo.join("Cargo.lock"), lock).unwrap();

    // Populate a 4 MiB shared dependency unit.
    f.pool(&f.repo, roots, &["attach", "--no-seed"]);
    let active_target = fs::read_link(f.repo.join("target")).unwrap();
    let active_slot = active_target.parent().unwrap().to_path_buf();
    fs::write(active_slot.join("last-rustc"), rustc.as_os_str().as_encoded_bytes()).unwrap();
    let big = vec![b'x'; 4 << 20];
    seed_external_unit(&active_target.join("debug"), &active_target, "dep", "1.0.0", "1111111111111111", 55, 3001, &[], &big);
    f.pool(&f.repo, roots, &["snapshot-after-build", active_slot.to_str().unwrap()]);
    let shared_unit = f.roots[0].join("shared/units/reg/dep-1.0.0/debug__1111111111111111__55__3001");
    assert!(shared_unit.is_dir());

    // Give the active held slot an active `debug/incremental` cache.
    fs::create_dir_all(active_target.join("debug/incremental/app-0")).unwrap();
    fs::write(active_target.join("debug/incremental/app-0/cache"), vec![1; 4 << 20]).unwrap();

    // Make `a` (15d old) and `b` (10d old) idle held slots, each holding 8 MiB.
    let t_a = fs::read_link(a.join("target")).unwrap();
    let t_b = fs::read_link(b.join("target")).unwrap();
    fs::write(t_a.join("blob"), vec![2; 8 << 20]).unwrap();
    fs::write(t_b.join("blob"), vec![3; 8 << 20]).unwrap();
    backdate_slot(t_a.parent().unwrap(), 15 * 86_400);
    backdate_slot(t_b.parent().unwrap(), 10 * 86_400);

    // Trigger disk pressure directly during a build (via the rustc wrapper) with
    // `CARGO_POOL_IDLE_LEASE_DAYS=5` and needing 4 MiB freed.
    let limit = limit_with_room(&f.roots[0], -(4 << 20));
    let out_dir = active_target.join("debug/deps");
    fs::create_dir_all(&out_dir).unwrap();
    let snap_lock = fs::File::create(active_slot.join("snapshot.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(snap_lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    success(
        f.command(env!("CARGO_BIN_EXE_cargo-pool"), &f.repo)
            .env("CARGO_POOL_DIRS", &f.roots[0])
            .env("CARGO_POOL_MAX_DISK_PERCENT", format!("{limit:.6}"))
            .env("CARGO_POOL_IDLE_LEASE_DAYS", "5")
            .args(["/bin/true", "--out-dir", out_dir.to_str().unwrap()])
            .output()
            .unwrap(),
    );
    drop(snap_lock);

    assert!(!t_a.exists(), "oldest excess idle-held slot should be evicted under pressure");
    assert!(
        fs::symlink_metadata(a.join("target")).unwrap().is_dir()
            && !fs::symlink_metadata(a.join("target")).unwrap().file_type().is_symlink(),
        "evicted idle worktree should have deferred attach re-armed"
    );
    assert!(t_b.exists(), "newest idle slot reserve should survive");
    assert!(shared_unit.exists(), "shared dependency cache must survive when evicting excess idle slots suffices");
    assert_eq!(
        fs::read_dir(active_target.join("debug/incremental")).unwrap().count(),
        1,
        "active held slot's incremental cache must survive"
    );
}

#[test]
fn gc_runs_globally_outside_git_repository() {
    let f = Fixture::new();
    let roots = &f.roots;
    f.pool(&f.repo, roots, &["install-wrapper"]);

    // Second independent repository in `f.dir/repo-b`.
    let repo_b = f.dir.join("repo-b");
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(repo_b.join("Cargo.toml"), "[package]\nname = \"repo-b\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(repo_b.join("src/main.rs"), "fn main() {}\n").unwrap();
    f.git(&repo_b, &["init", "-q"]);
    f.git(&repo_b, &["add", "."]);
    f.git(&repo_b, &["commit", "-qm", "init"]);

    // Repo A on root 0: one stale slot (worktree deleted), one idle held slot (10d), one active held slot.
    let stale_wt = f.worktree("stale");
    let idle_a = f.worktree("idle-a");
    let active_a = f.worktree("active-a");
    f.pool(&stale_wt, &roots[..1], &["attach", "--no-seed"]);
    f.pool(&idle_a, &roots[..1], &["attach", "--no-seed"]);
    f.pool(&active_a, &roots[..1], &["attach", "--no-seed"]);
    let stale_target = fs::read_link(stale_wt.join("target")).unwrap();
    let idle_a_target = fs::read_link(idle_a.join("target")).unwrap();
    let active_a_target = fs::read_link(active_a.join("target")).unwrap();
    fs::remove_dir_all(&stale_wt).unwrap();
    backdate_slot(idle_a_target.parent().unwrap(), 10 * 86_400);

    // Repo B on root 1: one very old free slot (40d), one idle held slot (10d).
    let wt_b_free = f.dir.join("wt-b-free");
    f.git(&repo_b, &["worktree", "add", "-qb", "b-free", wt_b_free.to_str().unwrap()]);
    let wt_b_idle = f.dir.join("wt-b-idle");
    f.git(&repo_b, &["worktree", "add", "-qb", "b-idle", wt_b_idle.to_str().unwrap()]);
    f.pool(&wt_b_free, &roots[1..], &["attach", "--no-seed"]);
    f.pool(&wt_b_idle, &roots[1..], &["attach", "--no-seed"]);
    let b_free_target = fs::read_link(wt_b_free.join("target")).unwrap();
    let b_idle_target = fs::read_link(wt_b_idle.join("target")).unwrap();
    f.pool(&wt_b_free, &roots[1..], &["detach"]);
    backdate_slot(b_free_target.parent().unwrap(), 40 * 86_400);
    backdate_slot(b_idle_target.parent().unwrap(), 10 * 86_400);

    // Old shared dependency unit (40d) in root 0.
    let old_shared = roots[0].join("shared/units/reg/old-1.0.0/debug__1111111111111111__55__3001");
    fs::create_dir_all(&old_shared).unwrap();
    fs::write(old_shared.join("meta.json"), "{}").unwrap();
    let forty_days_ago = SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    fs::File::open(&old_shared).unwrap().set_modified(forty_days_ago).unwrap();

    // Run `gc` from `f.dir` (outside any git repository!).
    let dry = f.pool(&f.dir, roots, &["gc", "--detach-idle-days", "5", "--max-age-days", "30", "--dry-run"]);
    assert!(dry.contains("would detach idle slot"));
    assert!(dry.contains("would remove slot"));
    assert!(dry.contains("would remove 1 shared dependency units"));
    assert!(b_free_target.exists() && old_shared.exists());

    let out = f.pool(&f.dir, roots, &["gc", "--detach-idle-days", "5", "--max-age-days", "30"]);
    assert!(out.contains("detached idle slot"));
    assert!(out.contains("removing slot"));
    assert!(out.contains("removed 1 shared dependency units"));

    // Stale slot in Repo A was reclaimed to free.
    let stale_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(stale_target.parent().unwrap().join("slot.json")).unwrap()).unwrap();
    assert!(stale_meta["lease"].is_null(), "stale slot should be reclaimed globally");

    // Idle held slots in BOTH repos were detached to free (and kept warm since 10d < 30d), with
    // deferred attach re-armed on their worktrees.
    for (wt, target) in [(&idle_a, &idle_a_target), (&wt_b_idle, &b_idle_target)] {
        assert!(target.exists(), "10d idle slot should stay warm under --max-age-days 30");
        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(target.parent().unwrap().join("slot.json")).unwrap()).unwrap();
        assert!(meta["lease"].is_null(), "idle slot should be free");
        let link_meta = fs::symlink_metadata(wt.join("target")).unwrap();
        assert!(link_meta.is_dir() && !link_meta.file_type().is_symlink());
    }

    // Active held slot in Repo A is untouched.
    assert_eq!(fs::read_link(active_a.join("target")).unwrap(), active_a_target);

    // 40-day-old free slot in Repo B and 40-day-old shared unit were pruned.
    assert!(!b_free_target.exists(), "40d free slot in repo-b should be pruned globally");
    assert!(!old_shared.exists(), "40d shared unit should be pruned globally");

    // Re-running globally with `--max-age-days 7` prunes the 10-day-old detached slots too.
    f.pool(&f.dir, roots, &["gc", "--max-age-days", "7"]);
    assert!(!idle_a_target.exists() && !b_idle_target.exists());

    // Global `cargo-pool.idleLeaseDays` in ~/.gitconfig also applies when running `gc` outside a repo.
    f.git(&f.repo, &["config", "--global", "cargo-pool.idleLeaseDays", "5"]);
    backdate_slot(active_a_target.parent().unwrap(), 10 * 86_400);
    f.pool(&f.dir, roots, &["gc"]);
    let active_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(active_a_target.parent().unwrap().join("slot.json")).unwrap()).unwrap();
    assert!(active_meta["lease"].is_null(), "global git config idleLeaseDays should detach idle slot outside a repo");
}
