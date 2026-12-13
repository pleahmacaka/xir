//! Hardware counters through perf_event_open (instructions, cycles), user space
//! only, counting the executor thread. Absent PMU or a strict perf_event_paranoid
//! makes them unavailable; the profiler then prints n/a.

#[cfg(target_arch = "x86_64")]
const SYS_PERF_EVENT_OPEN: libc::c_long = 298;
#[cfg(target_arch = "aarch64")]
const SYS_PERF_EVENT_OPEN: libc::c_long = 241;

pub struct Counters {
    instr: i32,
    cycles: i32,
}

fn open(config: u64) -> Option<i32> {
    // struct perf_event_attr, PERF_ATTR_SIZE_VER7 = 128 bytes
    let mut attr = [0u8; 128];
    attr[0..4].copy_from_slice(&0u32.to_ne_bytes()); // PERF_TYPE_HARDWARE
    attr[4..8].copy_from_slice(&128u32.to_ne_bytes());
    attr[8..16].copy_from_slice(&config.to_ne_bytes());
    let flags: u64 = (1 << 5) | (1 << 6); // exclude_kernel, exclude_hv
    attr[40..48].copy_from_slice(&flags.to_ne_bytes());
    let fd = unsafe { libc::syscall(SYS_PERF_EVENT_OPEN, attr.as_ptr(), 0, -1, -1, 0) };
    if fd < 0 { None } else { Some(fd as i32) }
}

fn read(fd: i32) -> u64 {
    let mut v = 0u64;
    unsafe { libc::read(fd, (&mut v as *mut u64).cast(), 8) };
    v
}

impl Counters {
    pub fn open() -> Option<Counters> {
        let instr = open(1)?;
        match open(0) {
            Some(cycles) => Some(Counters { instr, cycles }),
            None => {
                unsafe { libc::close(instr) };
                None
            }
        }
    }

    /// (instructions, cycles) so far.
    pub fn read(&mut self) -> (u64, u64) {
        (read(self.instr), read(self.cycles))
    }
}
