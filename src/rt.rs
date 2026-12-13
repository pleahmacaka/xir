//! The Xir runtime: executor, tasks, regions, IO, fs sandbox, deterministic
//! scheduling, module slots, async stack traces and the profiler.
//!
//! All Xir code runs on one executor thread. Blocking file IO runs on a small
//! pool of sandboxed threads; their results are handed back to the executor.
//!
//! Task model: each task owns a stack of coroutine handles (root at the bottom,
//! the innermost awaited call on top). Calls start eagerly; a caller that finds
//! its callee suspended pushes the callee's handle (`xir_rt_push`) and suspends
//! too, so pushes in one run arrive innermost first.

use crate::sandbox;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::mpsc;
use std::time::Instant;

pub type Handle = *mut c_void;

/// Coroutine helpers exported by the main module.
#[derive(Clone, Copy)]
pub struct Helpers {
    pub resume: extern "C" fn(Handle),
    pub destroy: extern "C" fn(Handle),
    pub done: extern "C" fn(Handle) -> i32,
    pub promise: extern "C" fn(Handle) -> *mut u8,
}

#[derive(Clone, Default)]
pub struct Config {
    /// Deterministic mode: seeded scheduling and virtual time.
    pub seed: Option<u64>,
    pub prof: bool,
    pub trace: Option<String>,
    pub fs_allow: Vec<String>,
    pub file: String,
}

/// Compiles a new generation of a module from the given source text. Returns
/// per-slot addresses and an opaque tracker.
pub type CompileFn = Box<dyn FnMut(usize, u32, &str) -> Result<(Vec<usize>, usize), String>>;
pub type RemoveFn = Box<dyn FnMut(usize)>;

pub struct ModState {
    pub name: String,
    pub path: String,
    /// Source mtime when last looked at (`None`: not yet), a cheap change filter.
    pub mtime: Option<std::time::SystemTime>,
    /// blake3 of the source the latest generation (or the last refused edit) came from.
    pub hash: String,
    /// Indexed by generation. `None` once removed.
    pub gens: Vec<Option<Gen>>,
}

pub struct Gen {
    /// Address for each global slot index (0 for slots of other modules).
    pub slot_addrs: Vec<usize>,
    pub refs: usize,
    pub tracker: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Sleep,
    Io,
    Task(*mut Task),
    Nursery(*mut Nursery),
}

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub cpu: u64,
    pub io: u64,
    pub sleep: u64,
    pub sched: u64,
    pub sync: u64,
    pub runs: u64,
    pub instr: u64,
    pub cycles: u64,
}

pub struct Task {
    id: u64,
    parent: u64,
    label: String,
    root: Handle,
    stack: Vec<Handle>,
    pending: Vec<Handle>,
    block: Block,
    block_since: u64,
    ready_since: u64,
    done: bool,
    waiters: Vec<*mut Task>,
    nursery: *mut Nursery,
    sites: Vec<*const c_char>,
    spawn_trace: Vec<String>,
    gens: Vec<u32>,
    stats: Stats,
    start: u64,
    end: u64,
    /// Tasks this task joined, with the time it spent waiting on each.
    joined: Vec<(u64, u64)>,
}

pub struct Nursery {
    owner: *mut Task,
    tasks: Vec<*mut Task>,
    running: usize,
}

struct Region {
    label: *const c_char,
    chunks: Vec<(*mut u8, std::alloc::Layout)>,
    cur: usize,
    end: usize,
    bytes: u64,
}

#[derive(Default)]
struct LabelStats {
    live: u64,
    peak: u64,
    allocs: u64,
}

enum OpResult {
    Pending,
    Buf(Result<Vec<u8>, i32>),
    Int(Result<i64, i32>),
}

struct Job {
    op: u64,
    kind: JobKind,
}

enum JobKind {
    Read(String),
    Write(String, Vec<u8>),
}

struct Done {
    op: u64,
    result: OpResult,
}

/// A finished task's profile row.
pub struct Row {
    pub id: u64,
    pub parent: u64,
    pub label: String,
    pub stats: Stats,
    pub start: u64,
    pub end: u64,
    pub joined: Vec<(u64, u64)>,
}

struct Slice {
    tid: u64,
    name: &'static str,
    ts: u64,
    dur: u64,
}

pub struct Runtime {
    cfg: Config,
    helpers: Helpers,
    t0: Instant,
    vclock: u64,
    rng: u64,
    next_id: u64,
    next_op: u64,
    seq: u64,
    current: *mut Task,
    ready: VecDeque<*mut Task>,
    timers: BinaryHeap<std::cmp::Reverse<(u64, u64, usize)>>,
    ops: HashMap<u64, (OpResult, *mut Task)>,
    jobs: Option<mpsc::Sender<Job>>,
    done_rx: mpsc::Receiver<Done>,
    inflight: usize,
    pub tasks_alive: i64,
    pub regions_alive: i64,
    pub frames_alive: i64,
    labels: HashMap<usize, LabelStats>,
    rows: Vec<Row>,
    slices: Vec<Slice>,
    pub mods: Vec<ModState>,
    /// Global slot index -> module index.
    pub slot_mod: Vec<usize>,
    main_gens: Vec<u32>,
    compile: Option<CompileFn>,
    remove: Option<RemoveFn>,
    perf: Option<crate::perf::Counters>,
    pub sandbox_mode: &'static str,
}

static RT: AtomicPtr<Runtime> = AtomicPtr::new(std::ptr::null_mut());

fn rt() -> &'static mut Runtime {
    let p = RT.load(Ordering::Relaxed);
    assert!(!p.is_null(), "xir runtime not initialized");
    unsafe { &mut *p }
}

fn cs(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

unsafe extern "C" {
    static mut stdout: *mut libc::FILE;
}

fn flush_stdout() {
    unsafe { libc::fflush(stdout) };
}

fn write_stdout(b: &[u8]) {
    unsafe { libc::fwrite(b.as_ptr().cast(), 1, b.len(), stdout) };
}

impl Runtime {
    fn now(&self) -> u64 {
        if self.cfg.seed.is_some() {
            self.vclock
        } else {
            self.t0.elapsed().as_nanos() as u64
        }
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn make_ready(&mut self, t: *mut Task) {
        let now = self.now();
        unsafe { (*t).ready_since = now };
        self.ready.push_back(t);
    }

    fn wake(&mut self, t: *mut Task) {
        let now = self.now();
        let task = unsafe { &mut *t };
        let waited = now.saturating_sub(task.block_since);
        match task.block {
            Block::Sleep => task.stats.sleep += waited,
            Block::Io => task.stats.io += waited,
            Block::Task(_) | Block::Nursery(_) => task.stats.sync += waited,
            Block::None => return,
        }
        task.block = Block::None;
        self.make_ready(t);
    }

    fn block_on(&mut self, t: *mut Task, b: Block) {
        let now = self.now();
        let task = unsafe { &mut *t };
        task.block = b;
        task.block_since = now;
    }

    fn gens_acquire(&mut self, gens: &[u32]) {
        for (m, g) in gens.iter().enumerate() {
            if let Some(Some(g_)) = self.mods[m].gens.get_mut(*g as usize) {
                g_.refs += 1;
            }
        }
    }

    fn gens_release(&mut self, gens: &[u32]) {
        for (m, g) in gens.iter().enumerate() {
            let latest = self.mods[m].gens.len() as u32 - 1;
            let mut drop_tracker = None;
            if let Some(slot) = self.mods[m].gens.get_mut(*g as usize)
                && let Some(g_) = slot
            {
                g_.refs -= 1;
                if g_.refs == 0 && *g != latest {
                    drop_tracker = Some(g_.tracker);
                    *slot = None;
                }
            }
            if let (Some(tr), Some(remove)) = (drop_tracker, self.remove.as_mut()) {
                remove(tr);
                if std::env::var_os("XIR_RELOAD_LOG").is_some() {
                    eprintln!("xir: module {} gen {g} unloaded", self.mods[m].name);
                }
            }
        }
    }

    fn latest_gens(&self) -> Vec<u32> {
        self.mods.iter().map(|m| m.gens.len() as u32 - 1).collect()
    }

    /// Recompile modules whose source changed. Runs at task scope boundaries (spawn).
    fn poll_reload(&mut self) {
        if self.compile.is_none() {
            return;
        }
        for m in 0..self.mods.len() {
            let mtime = std::fs::metadata(&self.mods[m].path)
                .and_then(|md| md.modified())
                .ok();
            if mtime.is_none() || mtime == self.mods[m].mtime {
                continue;
            }
            self.mods[m].mtime = mtime;
            let Ok(text) = std::fs::read_to_string(&self.mods[m].path) else {
                continue;
            };
            let hash = crate::driver::source_hash(&text);
            if hash == self.mods[m].hash {
                continue;
            }
            self.mods[m].hash = hash;
            let next = self.mods[m].gens.len() as u32;
            let compile = self.compile.as_mut().unwrap();
            match compile(m, next, &text) {
                Ok((slot_addrs, tracker)) => {
                    // the previous latest generation may now be unreferenced
                    let prev = next - 1;
                    self.mods[m].gens.push(Some(Gen {
                        slot_addrs,
                        refs: 0,
                        tracker,
                    }));
                    let mut drop_tracker = None;
                    if let Some(slot) = self.mods[m].gens.get_mut(prev as usize)
                        && let Some(g) = slot
                        && g.refs == 0
                    {
                        drop_tracker = Some(g.tracker);
                        *slot = None;
                    }
                    if let (Some(tr), Some(remove)) = (drop_tracker, self.remove.as_mut()) {
                        remove(tr);
                    }
                    eprintln!("xir: module {} reloaded (gen {next})", self.mods[m].name);
                }
                Err(e) => {
                    eprint!("{e}");
                    if !e.ends_with('\n') {
                        eprintln!();
                    }
                    eprintln!("xir: module {} kept at gen {}", self.mods[m].name, next - 1);
                }
            }
        }
    }

    fn perf_read(&mut self) -> (u64, u64) {
        self.perf.as_mut().map(|p| p.read()).unwrap_or((0, 0))
    }
}

pub fn init(
    cfg: Config,
    helpers: Helpers,
    mods: Vec<ModState>,
    slot_mod: Vec<usize>,
    compile: Option<CompileFn>,
    remove: Option<RemoveFn>,
) {
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel::<Done>();
    let allow = sandbox::Allow::new(&cfg.fs_allow);
    let mode = sandbox::spawn_pool(job_rx, done_tx, allow, 4, |job, allow| {
        let result = match job.kind {
            JobKind::Read(p) => OpResult::Buf(
                allow
                    .check(&p, false)
                    .and_then(|p| std::fs::read(p).map_err(os_code)),
            ),
            JobKind::Write(p, data) => OpResult::Int(allow.check(&p, true).and_then(|p| {
                std::fs::write(p, &data)
                    .map(|_| data.len() as i64)
                    .map_err(os_code)
            })),
        };
        Done { op: job.op, result }
    });
    let seed = cfg.seed;
    let perf = if cfg.prof {
        crate::perf::Counters::open()
    } else {
        None
    };
    let mut r = Box::new(Runtime {
        cfg,
        helpers,
        t0: Instant::now(),
        vclock: 0,
        rng: seed
            .map(|s| s.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
            .unwrap_or(1),
        next_id: 0,
        next_op: 1,
        seq: 0,
        current: std::ptr::null_mut(),
        ready: VecDeque::new(),
        timers: BinaryHeap::new(),
        ops: HashMap::new(),
        jobs: Some(job_tx),
        done_rx,
        inflight: 0,
        tasks_alive: 0,
        regions_alive: 0,
        frames_alive: 0,
        labels: HashMap::new(),
        rows: Vec::new(),
        slices: Vec::new(),
        mods,
        slot_mod,
        main_gens: Vec::new(),
        compile,
        remove,
        perf,
        sandbox_mode: mode,
    });
    r.main_gens = r.latest_gens();
    let gens = r.main_gens.clone();
    r.gens_acquire(&gens);
    RT.store(Box::into_raw(r), Ordering::Relaxed);
}

fn os_code(e: std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

// ---------- task lifecycle ----------

fn new_task(parent: *mut Task, label: String) -> *mut Task {
    let r = rt();
    r.next_id += 1;
    let (pid, mut trace) = if parent.is_null() {
        (0, Vec::new())
    } else {
        let p = unsafe { &*parent };
        let mut t: Vec<String> = p.sites.iter().rev().map(|s| cs(*s)).collect();
        t.extend(p.spawn_trace.iter().cloned());
        (p.id, t)
    };
    if !parent.is_null() {
        trace.insert(0, label.clone());
    }
    let gens = r.latest_gens();
    r.gens_acquire(&gens);
    r.tasks_alive += 1;
    let now = r.now();
    Box::into_raw(Box::new(Task {
        id: r.next_id,
        parent: pid,
        label,
        root: std::ptr::null_mut(),
        stack: Vec::new(),
        pending: Vec::new(),
        block: Block::None,
        block_since: now,
        ready_since: now,
        done: false,
        waiters: Vec::new(),
        nursery: std::ptr::null_mut(),
        sites: Vec::new(),
        spawn_trace: trace,
        gens,
        stats: Stats::default(),
        start: now,
        end: 0,
        joined: Vec::new(),
    }))
}

/// After the eager first run of a task's root call: record its stack and schedule it.
fn start(t: *mut Task, h: Handle) {
    let r = rt();
    let task = unsafe { &mut *t };
    task.root = h;
    if (r.helpers.done)(h) != 0 {
        task.pending.clear();
        finish(t);
        return;
    }
    task.stack.push(h);
    let p: Vec<Handle> = task.pending.drain(..).rev().collect();
    task.stack.extend(p);
    if task.block == Block::None {
        r.make_ready(t);
    }
}

fn finish(t: *mut Task) {
    let r = rt();
    let now = r.now();
    let task = unsafe { &mut *t };
    task.done = true;
    task.end = now;
    for w in std::mem::take(&mut task.waiters) {
        let since = unsafe { (*w).block_since };
        unsafe { (*w).joined.push((task.id, now.saturating_sub(since))) };
        r.wake(w);
    }
    let n = task.nursery;
    if !n.is_null() {
        let n = unsafe { &mut *n };
        n.running -= 1;
        if n.running == 0 && !n.owner.is_null() && unsafe { (*n.owner).block } == Block::Nursery(n)
        {
            let since = unsafe { (*n.owner).block_since };
            unsafe { (*n.owner).joined.push((task.id, now.saturating_sub(since))) };
            r.wake(n.owner);
        }
    }
}

fn free_task(t: *mut Task) {
    let r = rt();
    let task = unsafe { Box::from_raw(t) };
    if !task.root.is_null() {
        (r.helpers.destroy)(task.root);
    }
    r.gens_release(&task.gens);
    r.tasks_alive -= 1;
    if r.cfg.prof || r.cfg.trace.is_some() {
        r.rows.push(Row {
            id: task.id,
            parent: task.parent,
            label: task.label.clone(),
            stats: task.stats,
            start: task.start,
            end: task.end,
            joined: task.joined.clone(),
        });
    }
}

/// Run one task until it suspends, blocks or finishes.
fn run_task(t: *mut Task) {
    let r = rt();
    let now = r.now();
    // generated code mutates the task through its pointer while it runs: no long-lived borrows
    let task = || unsafe { &mut *t };
    task().stats.sched += now.saturating_sub(task().ready_since);
    task().stats.runs += 1;
    let prev = r.current;
    r.current = t;
    let tracing = r.cfg.trace.is_some();
    loop {
        let top = *task().stack.last().expect("task stack");
        let r = rt();
        let (i0, c0) = r.perf_read();
        let vt = r.now();
        let wall0 = r.t0.elapsed().as_nanos() as u64;
        (r.helpers.resume)(top);
        let r = rt();
        let (i1, c1) = r.perf_read();
        let cpu = r.t0.elapsed().as_nanos() as u64 - wall0;
        let s = &mut task().stats;
        s.cpu += cpu;
        s.instr += i1.wrapping_sub(i0);
        s.cycles += c1.wrapping_sub(c0);
        if tracing {
            let ts = if r.cfg.seed.is_some() { vt } else { wall0 };
            r.slices.push(Slice {
                tid: task().id,
                name: "run",
                ts,
                dur: cpu,
            });
        }
        if (r.helpers.done)(top) != 0 {
            task().stack.pop();
            if task().stack.is_empty() {
                finish(t);
                break;
            }
            continue;
        }
        let p: Vec<Handle> = task().pending.drain(..).rev().collect();
        task().stack.extend(p);
        if task().block == Block::None {
            r.make_ready(t);
        }
        break;
    }
    rt().current = prev;
}

fn deliver(d: Done) {
    let r = rt();
    r.inflight -= 1;
    if let Some((slot, t)) = r.ops.get_mut(&d.op) {
        *slot = d.result;
        let t = *t;
        r.wake(t);
    }
}

/// Drive the executor until `root` is done.
fn run_until(root: *mut Task) {
    loop {
        if unsafe { (*root).done } {
            return;
        }
        let r = rt();
        while let Ok(d) = r.done_rx.try_recv() {
            deliver(d);
        }
        let r = rt();
        let next = if r.cfg.seed.is_some() && r.ready.len() > 1 {
            let i = (r.rand() % r.ready.len() as u64) as usize;
            r.ready.remove(i)
        } else {
            r.ready.pop_front()
        };
        if let Some(t) = next {
            run_task(t);
            continue;
        }
        // nothing ready: wait for the earliest timer or an IO completion
        let now = r.now();
        if let Some(std::cmp::Reverse((deadline, _, _))) = r.timers.peek().copied() {
            if deadline > now {
                if r.cfg.seed.is_some() {
                    r.vclock = deadline;
                } else {
                    // output written so far becomes visible before the process idles
                    flush_stdout();
                    let wait = std::time::Duration::from_nanos(deadline - now);
                    if r.inflight > 0 {
                        if let Ok(d) = r.done_rx.recv_timeout(wait) {
                            deliver(d);
                            continue;
                        }
                    } else {
                        std::thread::sleep(wait);
                    }
                }
            }
            let r = rt();
            let now = r.now();
            while let Some(std::cmp::Reverse((d, _, t))) = r.timers.peek().copied() {
                if d > now {
                    break;
                }
                r.timers.pop();
                r.wake(t as *mut Task);
            }
            continue;
        }
        if r.inflight > 0 {
            flush_stdout();
            if let Ok(d) = r.done_rx.recv() {
                deliver(d);
            }
            continue;
        }
        die(8, "deadlock: every task is blocked".into());
    }
}

fn die(kind: u32, msg: String) -> ! {
    flush_stdout();
    let file = rt().cfg.file.clone();
    eprintln!("{file} R{kind:04} {msg}");
    unsafe { libc::exit(101) }
}

/// Run the entry point. `kind`: 0 sync unit, 1 sync i32, 2 async unit, 3 async i32.
pub fn run_main(entry: usize, kind: i32) -> i32 {
    let code = match kind {
        0 => {
            let f: extern "C" fn() = unsafe { std::mem::transmute(entry) };
            f();
            0
        }
        1 => {
            let f: extern "C" fn() -> i32 = unsafe { std::mem::transmute(entry) };
            f()
        }
        _ => {
            let f: extern "C" fn(*mut Task) -> Handle = unsafe { std::mem::transmute(entry) };
            let root = new_task(std::ptr::null_mut(), "main".into());
            rt().current = root;
            let t0 = rt().t0.elapsed().as_nanos() as u64;
            let h = f(root);
            unsafe { (*root).stats.cpu += rt().t0.elapsed().as_nanos() as u64 - t0 };
            start(root, h);
            rt().current = std::ptr::null_mut();
            run_until(root);
            let code = if kind == 3 {
                unsafe { *((rt().helpers.promise)(h) as *const i32) }
            } else {
                0
            };
            free_task(root);
            code
        }
    };
    flush_stdout();
    code
}

/// Leak check, profile and trace output. Returns false if anything leaked.
pub fn finish_run() -> bool {
    let r = rt();
    let gens = r.main_gens.clone();
    r.gens_release(&gens);
    let ok = r.tasks_alive == 0 && r.regions_alive == 0 && r.frames_alive == 0;
    if !ok {
        flush_stdout();
        eprintln!(
            "{} R0007 leak at exit: tasks={} regions={} frames={}",
            r.cfg.file, r.tasks_alive, r.regions_alive, r.frames_alive
        );
    }
    if r.cfg.prof {
        eprint!("{}", report(r));
    }
    if let Some(path) = r.cfg.trace.clone() {
        if let Err(e) = std::fs::write(&path, trace_json(r)) {
            eprintln!("{path} E0404 {e}");
        } else {
            eprintln!("trace written to {path}");
        }
    }
    drop(r.jobs.take());
    ok
}

// ---------- profiler output ----------

fn ms(ns: u64) -> String {
    format!("{:.3}", ns as f64 / 1e6)
}

fn report(r: &Runtime) -> String {
    let mut out = String::new();
    let hw = r.perf.is_some();
    out.push_str(&format!(
        "prof mode={} sandbox={} hw_counters={}\n",
        if r.cfg.seed.is_some() {
            "deterministic"
        } else {
            "real"
        },
        r.sandbox_mode,
        if hw { "on" } else { "n/a" }
    ));
    out.push_str(
        "task\tparent\tlabel\tcpu_ms\tio_ms\tsleep_ms\tsched_ms\tjoin_ms\truns\tinstr\tcycles\n",
    );
    let mut rows: Vec<&Row> = r.rows.iter().collect();
    rows.sort_by_key(|x| x.id);
    for x in &rows {
        let s = x.stats;
        let (i, c) = if hw {
            (s.instr.to_string(), s.cycles.to_string())
        } else {
            ("n/a".into(), "n/a".into())
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            x.id,
            x.parent,
            x.label,
            ms(s.cpu),
            ms(s.io),
            ms(s.sleep),
            ms(s.sched),
            ms(s.sync),
            s.runs,
            i,
            c
        ));
    }
    out.push_str("region\tpeak_bytes\tallocs\n");
    let mut labels: Vec<(String, &LabelStats)> = r
        .labels
        .iter()
        .map(|(k, v)| (cs(*k as *const c_char), v))
        .collect();
    labels.sort_by(|a, b| b.1.peak.cmp(&a.1.peak).then(a.0.cmp(&b.0)));
    for (l, s) in labels {
        out.push_str(&format!("{l}\t{}\t{}\n", s.peak, s.allocs));
    }
    out.push_str(&format!("critical_path\t{}\n", critical_path(&rows)));
    out
}

/// From the root, follow the joined child that kept its parent waiting longest.
fn critical_path(rows: &[&Row]) -> String {
    let by_id: HashMap<u64, &&Row> = rows.iter().map(|r| (r.id, r)).collect();
    let Some(mut cur) = rows.iter().find(|r| r.parent == 0) else {
        return "-".into();
    };
    let mut parts = Vec::new();
    loop {
        let s = cur.stats;
        let dominant = [
            ("cpu", s.cpu),
            ("io", s.io),
            ("sleep", s.sleep),
            ("sched", s.sched),
            ("join", s.sync),
        ]
        .into_iter()
        .max_by_key(|x| x.1)
        .unwrap();
        parts.push(format!(
            "{} ({}ms, mostly {})",
            cur.label,
            ms(cur.end.saturating_sub(cur.start)),
            dominant.0
        ));
        let next = cur
            .joined
            .iter()
            .filter(|(_, w)| *w > 0)
            .max_by_key(|(_, w)| *w)
            .and_then(|(id, _)| by_id.get(id));
        match next {
            Some(n) => cur = n,
            None => break,
        }
    }
    parts.join(" -> ")
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Chrome trace event format (opens in Perfetto and chrome://tracing).
fn trace_json(r: &Runtime) -> String {
    let mut ev = Vec::new();
    for row in &r.rows {
        ev.push(format!(
            "{{\"name\":\"thread_name\",\"ph\":\"M\",\"pid\":1,\"tid\":{},\"args\":{{\"name\":{}}}}}",
            row.id,
            json_str(&format!("{} {}", row.id, row.label))
        ));
        ev.push(format!(
            "{{\"name\":{},\"cat\":\"task\",\"ph\":\"X\",\"pid\":1,\"tid\":{},\"ts\":{:.3},\"dur\":{:.3}}}",
            json_str("lifetime"),
            row.id,
            row.start as f64 / 1e3,
            row.end.saturating_sub(row.start) as f64 / 1e3
        ));
    }
    for s in &r.slices {
        ev.push(format!(
            "{{\"name\":\"{}\",\"cat\":\"run\",\"ph\":\"X\",\"pid\":2,\"tid\":{},\"ts\":{:.3},\"dur\":{:.3}}}",
            s.name,
            s.tid,
            s.ts as f64 / 1e3,
            s.dur as f64 / 1e3
        ));
    }
    format!(
        "{{\"traceEvents\":[\n{}\n],\"displayTimeUnit\":\"ms\"}}\n",
        ev.join(",\n")
    )
}

// ---------- entry points called by generated code ----------

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_trap(
    kind: u32,
    file: *const c_char,
    line: u32,
    col: u32,
    func: *const c_char,
) {
    flush_stdout();
    let msg = match kind {
        1 => "integer overflow",
        2 => "division by zero",
        3 => "index out of bounds",
        4 => "shift amount out of range",
        5 => "cast value out of range",
        6 => "res misuse: val() on an error, or fail(0)",
        _ => "trap",
    };
    let mut line_out = format!("{}:{line}:{col} R{kind:04} {msg} in {}", cs(file), cs(func));
    let p = RT.load(Ordering::Relaxed);
    if !p.is_null() {
        let cur = unsafe { (*p).current };
        if !cur.is_null() {
            let t = unsafe { &*cur };
            let mut frames: Vec<String> = t.sites.iter().rev().map(|s| cs(*s)).collect();
            frames.extend(t.spawn_trace.iter().cloned());
            if !frames.is_empty() {
                line_out.push_str(&format!(" | async: {}", frames.join(" <- ")));
            }
        }
    }
    eprintln!("{line_out}");
    unsafe { libc::exit(101) }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_region_new(label: *const c_char) -> *mut c_void {
    let r = rt();
    r.regions_alive += 1;
    Box::into_raw(Box::new(Region {
        label,
        chunks: Vec::new(),
        cur: 0,
        end: 0,
        bytes: 0,
    }))
    .cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_region_free(reg: *mut c_void) {
    let r = rt();
    let reg = unsafe { Box::from_raw(reg as *mut Region) };
    for (p, l) in &reg.chunks {
        unsafe { std::alloc::dealloc(*p, *l) };
    }
    if let Some(s) = r.labels.get_mut(&(reg.label as usize)) {
        s.live -= reg.bytes;
    }
    r.regions_alive -= 1;
}

const CHUNK: usize = 64 * 1024;

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_alloc(reg: *mut c_void, size: u64, align: u64) -> *mut u8 {
    let r = rt();
    let reg = unsafe { &mut *(reg as *mut Region) };
    let (size, align) = (size as usize, align.max(1) as usize);
    let s = r.labels.entry(reg.label as usize).or_default();
    s.allocs += 1;
    s.live += size as u64;
    s.peak = s.peak.max(s.live);
    reg.bytes += size as u64;
    if size == 0 {
        return align as *mut u8;
    }
    let at = (reg.cur + align - 1) & !(align - 1);
    if reg.cur != 0 && at + size <= reg.end {
        reg.cur = at + size;
        return at as *mut u8;
    }
    let cap = if size + align > CHUNK / 4 {
        size
    } else {
        CHUNK
    };
    let layout = std::alloc::Layout::from_size_align(cap, align.max(16)).expect("allocation size");
    let p = unsafe { std::alloc::alloc(layout) };
    if p.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    reg.chunks.push((p, layout));
    if cap == CHUNK {
        reg.cur = p as usize + size;
        reg.end = p as usize + cap;
    }
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_frame_alloc(size: u64) -> *mut c_void {
    rt().frames_alive += 1;
    let p = unsafe { libc::malloc(size as usize) };
    if p.is_null() {
        die(9, "out of memory for a coroutine frame".into());
    }
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_frame_free(p: *mut c_void) {
    if !p.is_null() {
        rt().frames_alive -= 1;
        unsafe { libc::free(p) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_print(kind: u32, bits: i64, p: *const u8, n: i64) {
    match kind {
        0 => write_stdout(bits.to_string().as_bytes()),
        1 => write_stdout((bits as u64).to_string().as_bytes()),
        2 => write_stdout(format!("{:?}", f64::from_bits(bits as u64)).as_bytes()),
        3 => write_stdout(if bits != 0 { b"true" } else { b"false" }),
        4 => write_stdout(unsafe { std::slice::from_raw_parts(p, n as usize) }),
        _ => write_stdout(b"\n"),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_now_ns() -> i64 {
    rt().now() as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_call_begin(t: *mut Task, site: *const c_char) {
    unsafe { (*t).sites.push(site) };
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_call_end(t: *mut Task) {
    unsafe { (*t).sites.pop() };
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_push(t: *mut Task, h: Handle) {
    unsafe { (*t).pending.push(h) };
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_sleep(t: *mut Task, ms: i64) {
    let r = rt();
    r.block_on(t, Block::Sleep);
    let deadline = r.now() + (ms.max(0) as u64).saturating_mul(1_000_000);
    r.seq += 1;
    let seq = r.seq;
    r.timers
        .push(std::cmp::Reverse((deadline, seq, t as usize)));
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_yield(_t: *mut Task) {}

fn submit(t: *mut Task, kind: JobKind) -> i64 {
    let r = rt();
    let op = r.next_op;
    r.next_op += 1;
    r.ops.insert(op, (OpResult::Pending, t));
    r.inflight += 1;
    r.jobs
        .as_ref()
        .unwrap()
        .send(Job { op, kind })
        .expect("io pool");
    if r.cfg.seed.is_some() {
        // deterministic: complete in place; the task only yields
        let d = r.done_rx.recv().expect("io pool");
        let r = rt();
        r.inflight -= 1;
        r.ops.get_mut(&d.op).unwrap().0 = d.result;
    } else {
        r.block_on(t, Block::Io);
    }
    op as i64
}

fn bytes(p: *const u8, n: i64) -> String {
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, n as usize) }).into_owned()
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_read_file(t: *mut Task, p: *const u8, n: i64) -> i64 {
    submit(t, JobKind::Read(bytes(p, n)))
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_write_file(
    t: *mut Task,
    p: *const u8,
    n: i64,
    d: *const u8,
    dn: i64,
) -> i64 {
    let data = unsafe { std::slice::from_raw_parts(d, dn as usize) }.to_vec();
    submit(t, JobKind::Write(bytes(p, n), data))
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_op_buf(
    _t: *mut Task,
    op: i64,
    reg: *mut c_void,
    out_p: *mut *mut u8,
    out_n: *mut i64,
) -> i32 {
    let (res, _) = rt().ops.remove(&(op as u64)).expect("io op");
    match res {
        OpResult::Buf(Ok(v)) => {
            let p = xir_rt_alloc(reg, v.len() as u64, 1);
            unsafe {
                std::ptr::copy_nonoverlapping(v.as_ptr(), p, v.len());
                *out_p = p;
                *out_n = v.len() as i64;
            }
            0
        }
        OpResult::Buf(Err(code)) => {
            unsafe {
                *out_p = std::ptr::dangling_mut();
                *out_n = 0;
            }
            code
        }
        _ => unreachable!("io op kind"),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_op_i64(_t: *mut Task, op: i64, out: *mut i64) -> i32 {
    let (res, _) = rt().ops.remove(&(op as u64)).expect("io op");
    match res {
        OpResult::Int(Ok(v)) => {
            unsafe { *out = v };
            0
        }
        OpResult::Int(Err(code)) => {
            unsafe { *out = 0 };
            code
        }
        _ => unreachable!("io op kind"),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_task_new(
    parent: *mut Task,
    slot: *mut *mut Nursery,
    label: *const c_char,
) -> *mut Task {
    rt().poll_reload();
    let t = new_task(parent, cs(label));
    unsafe {
        if (*slot).is_null() {
            *slot = Box::into_raw(Box::new(Nursery {
                owner: parent,
                tasks: Vec::new(),
                running: 0,
            }));
        }
        let n = &mut **slot;
        n.tasks.push(t);
        n.running += 1;
        (*t).nursery = n;
    }
    rt().current = t;
    t
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_task_start(parent: *mut Task, t: *mut Task, h: Handle) {
    start(t, h);
    rt().current = parent;
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_task_done(t: *mut Task) -> i32 {
    unsafe { (*t).done as i32 }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_wait_task(cur: *mut Task, t: *mut Task) {
    rt().block_on(cur, Block::Task(t));
    unsafe { (*t).waiters.push(cur) };
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_task_root(t: *mut Task) -> Handle {
    unsafe { (*t).root }
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_nursery_done(_cur: *mut Task, slot: *mut *mut Nursery) -> i32 {
    let n = unsafe { *slot };
    (n.is_null() || unsafe { (*n).running } == 0) as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_nursery_block(cur: *mut Task, slot: *mut *mut Nursery) {
    let n = unsafe { *slot };
    unsafe { (*n).owner = cur };
    rt().block_on(cur, Block::Nursery(n));
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_nursery_free(slot: *mut *mut Nursery) {
    let n = unsafe { *slot };
    if n.is_null() {
        return;
    }
    let n = unsafe { Box::from_raw(n) };
    for t in n.tasks {
        free_task(t);
    }
    unsafe { *slot = std::ptr::null_mut() };
}

#[unsafe(no_mangle)]
pub extern "C" fn xir_rt_slot(i: u32) -> usize {
    let r = rt();
    let m = r.slot_mod[i as usize];
    let g = if r.current.is_null() {
        r.main_gens[m]
    } else {
        unsafe { (&(*r.current).gens)[m] }
    };
    match &r.mods[m].gens[g as usize] {
        Some(g_) => g_.slot_addrs[i as usize],
        None => die(
            10,
            format!("module {} gen {g} called after unload", r.mods[m].name),
        ),
    }
}

/// Every runtime symbol generated code may reference.
pub fn symbols() -> Vec<(&'static str, usize)> {
    vec![
        ("xir_rt_trap", xir_rt_trap as *const () as usize),
        ("xir_rt_region_new", xir_rt_region_new as *const () as usize),
        (
            "xir_rt_region_free",
            xir_rt_region_free as *const () as usize,
        ),
        ("xir_rt_alloc", xir_rt_alloc as *const () as usize),
        (
            "xir_rt_frame_alloc",
            xir_rt_frame_alloc as *const () as usize,
        ),
        ("xir_rt_frame_free", xir_rt_frame_free as *const () as usize),
        ("xir_rt_print", xir_rt_print as *const () as usize),
        ("xir_rt_now_ns", xir_rt_now_ns as *const () as usize),
        ("xir_rt_call_begin", xir_rt_call_begin as *const () as usize),
        ("xir_rt_call_end", xir_rt_call_end as *const () as usize),
        ("xir_rt_push", xir_rt_push as *const () as usize),
        ("xir_rt_sleep", xir_rt_sleep as *const () as usize),
        ("xir_rt_yield", xir_rt_yield as *const () as usize),
        ("xir_rt_read_file", xir_rt_read_file as *const () as usize),
        ("xir_rt_write_file", xir_rt_write_file as *const () as usize),
        ("xir_rt_op_buf", xir_rt_op_buf as *const () as usize),
        ("xir_rt_op_i64", xir_rt_op_i64 as *const () as usize),
        ("xir_rt_task_new", xir_rt_task_new as *const () as usize),
        ("xir_rt_task_start", xir_rt_task_start as *const () as usize),
        ("xir_rt_task_done", xir_rt_task_done as *const () as usize),
        ("xir_rt_wait_task", xir_rt_wait_task as *const () as usize),
        ("xir_rt_task_root", xir_rt_task_root as *const () as usize),
        (
            "xir_rt_nursery_done",
            xir_rt_nursery_done as *const () as usize,
        ),
        (
            "xir_rt_nursery_block",
            xir_rt_nursery_block as *const () as usize,
        ),
        (
            "xir_rt_nursery_free",
            xir_rt_nursery_free as *const () as usize,
        ),
        ("xir_rt_slot", xir_rt_slot as *const () as usize),
    ]
}
