//! fs sandbox for program IO. Two layers:
//! - prefix check: every path is resolved (symlinks followed) and must lie under
//!   an allow-list entry. Always on.
//! - Landlock (Linux LSM): the IO threads restrict themselves to the allow-list,
//!   so even a bug in the check cannot reach other files. Used when the kernel has it.
//!
//! The executor thread is not restricted: it still compiles replaced modules.

use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Allow {
    roots: Vec<PathBuf>,
}

/// Lexical normalization of an absolute path (`.` and `..` removed).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(x) => out.push(x),
            _ => {}
        }
    }
    out
}

fn absolute(p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| "/".into())
            .join(p)
    }
}

/// Resolve symlinks as far as the path exists, then append the rest.
fn resolve(p: &Path) -> PathBuf {
    let p = normalize(p);
    if let Ok(c) = std::fs::canonicalize(&p) {
        return c;
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent != p => resolve(parent).join(name),
        _ => p,
    }
}

impl Allow {
    pub fn new(entries: &[String]) -> Allow {
        Allow {
            roots: entries.iter().map(|e| resolve(Path::new(e))).collect(),
        }
    }

    pub fn allows(&self, p: &Path) -> bool {
        self.roots.iter().any(|r| p.starts_with(r))
    }

    /// The resolved path if it is inside the allow-list, else EACCES.
    pub fn check(&self, path: &str, _write: bool) -> Result<PathBuf, i32> {
        let p = resolve(&absolute(path));
        if self.allows(&p) {
            Ok(p)
        } else {
            Err(libc::EACCES)
        }
    }

    /// Compile-time form: lexical only (the build machine is not the destination).
    pub fn allows_literal(entries: &[String], path: &str) -> bool {
        let p = normalize(Path::new(path));
        entries
            .iter()
            .any(|e| p.starts_with(normalize(Path::new(e))))
    }
}

// ---------- Landlock ----------

const SYS_CREATE: libc::c_long = 444;
const SYS_ADD_RULE: libc::c_long = 445;
const SYS_RESTRICT: libc::c_long = 446;
const RULE_PATH_BENEATH: libc::c_long = 1;
const CREATE_VERSION: libc::c_long = 1;
const READ_FILE: u64 = 1 << 2;
const WRITE_FILE: u64 = 1 << 1;
const READ_DIR: u64 = 1 << 3;
const MAKE_REG: u64 = 1 << 8;
const TRUNCATE: u64 = 1 << 14;

#[repr(C, packed)]
struct PathBeneath {
    allowed: u64,
    parent_fd: i32,
}

fn landlock_abi() -> i64 {
    unsafe { libc::syscall(SYS_CREATE, std::ptr::null::<u64>(), 0usize, CREATE_VERSION) }
}

/// Restrict the calling thread to the allow-list. Returns false if Landlock is unavailable.
fn landlock_restrict(allow: &Allow) -> bool {
    let abi = landlock_abi();
    if abi < 1 {
        return false;
    }
    let file_rights = READ_FILE | WRITE_FILE | if abi >= 3 { TRUNCATE } else { 0 };
    let handled = file_rights | READ_DIR | MAKE_REG;
    unsafe {
        let attr: u64 = handled;
        let fd = libc::syscall(SYS_CREATE, &attr as *const u64, 8usize, 0) as i32;
        if fd < 0 {
            return false;
        }
        for root in &allow.roots {
            let Ok(c) = std::ffi::CString::new(root.as_os_str().as_encoded_bytes()) else {
                continue;
            };
            let pfd = libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if pfd < 0 {
                continue;
            }
            let is_dir = std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false);
            let rule = PathBeneath {
                allowed: if is_dir { handled } else { file_rights },
                parent_fd: pfd,
            };
            libc::syscall(
                SYS_ADD_RULE,
                fd as libc::c_long,
                RULE_PATH_BENEATH,
                &rule as *const PathBeneath,
                0,
            );
            libc::close(pfd);
        }
        let ok = libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::syscall(SYS_RESTRICT, fd as libc::c_long, 0) == 0;
        libc::close(fd);
        ok
    }
}

/// Start `n` IO threads. Each restricts itself with Landlock before taking jobs.
/// Returns the sandbox mode in effect: "landlock+prefix" or "prefix".
pub fn spawn_pool<J: Send + 'static, D: Send + 'static>(
    jobs: Receiver<J>,
    done: Sender<D>,
    allow: Allow,
    n: usize,
    handler: fn(J, &Allow) -> D,
) -> &'static str {
    let jobs = Arc::new(Mutex::new(jobs));
    let (mode_tx, mode_rx) = std::sync::mpsc::channel();
    for _ in 0..n {
        let (jobs, done, allow, mode_tx) =
            (jobs.clone(), done.clone(), allow.clone(), mode_tx.clone());
        std::thread::Builder::new()
            .name("xir-io".into())
            .spawn(move || {
                let _ = mode_tx.send(landlock_restrict(&allow));
                loop {
                    let job = match jobs.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return };
                    if done.send(handler(job, &allow)).is_err() {
                        return;
                    }
                }
            })
            .expect("io thread");
    }
    let all = (0..n).all(|_| mode_rx.recv().unwrap_or(false));
    if all { "landlock+prefix" } else { "prefix" }
}
