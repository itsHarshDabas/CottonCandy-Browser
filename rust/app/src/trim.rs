//! Gives back memory that only holds a copy of Chromium's own program code (Linux).
//!
//! Most of a Chromium process's memory on Linux isn't the page it shows: it is pages of `libcef.so` (about
//! 280 MB of program code) that the process once ran and that stay mapped into it. Starting up and loading a
//! page runs a lot of code once and never again, and the kernel maps code in 64 KB pieces around each piece
//! that runs, so a renderer that runs a few MB of code holds tens of MB of it. Every process holds its own
//! mapping of those pages, and every one of them counts.
//!
//! `trim` asks each CottonCandy process to drop its mappings of code and read-only data that it isn't
//! changing (`madvise(MADV_DONTNEED)` on clean, private, file-backed ranges). Nothing is lost: the bytes are
//! still in the file and the page cache, and the next time the process runs that code the kernel maps the
//! page again in about a microsecond. Only what the process keeps running comes back.
//!
//! Ranges are worked out once, at the start of `main`, from `/proc/self/smaps`: at that point only libraries
//! the program links to are loaded, and those are never unloaded, so the addresses stay valid. Writable data,
//! and read-only data that was changed (relocations), are never touched.
//!
//! The browser trims itself directly. Chromium's helper processes (renderers, GPU, network, ...) are started
//! from the zygote, which also runs `main`, so they inherit its ranges and a signal handler that trims them;
//! the browser sends that signal to every helper process that runs this program, and to nothing else. The
//! handler only calls `madvise`, which is allowed inside Chromium's sandbox.

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MAX_RANGES: usize = 512;
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    static mut RANGES: [(usize, usize); MAX_RANGES] = [(0, 0); MAX_RANGES];

    fn signal() -> i32 {
        // glibc keeps SIGRTMIN and SIGRTMIN+1 for itself (libc::SIGRTMIN() already skips them); Chromium
        // catches none of the real-time signals.
        libc::SIGRTMIN() + 6
    }

    /// The program-code ranges of this process that can be dropped safely (see the module comment).
    fn clean_ranges(smaps: &str) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut current: Option<(usize, usize)> = None;
        let mut dirty = 0u64;
        let mut finish = |current: &mut Option<(usize, usize)>, dirty: u64| {
            if let (Some(r), 0) = (current.take(), dirty) {
                out.push(r);
            }
        };
        for line in smaps.lines() {
            let mut parts = line.split_whitespace();
            let Some(first) = parts.next() else { continue };
            if !first.ends_with(':') {
                // A new mapping: "start-end perms offset dev inode path".
                finish(&mut current, dirty);
                dirty = 0;
                let perms = parts.next().unwrap_or("");
                let path = parts.nth(3).unwrap_or("");
                // Only private file mappings of the program and its libraries, and only code (r-x) or
                // read-only data (r--). Never shared memory, fonts or data files.
                let wanted = path.starts_with('/')
                    && (path.contains(".so")
                        || path.ends_with("/cottoncandy")
                        || path.ends_with("cottoncandy.exe"))
                    && (perms == "r-xp" || perms == "r--p");
                if let (true, Some((a, b))) = (wanted, first.split_once('-')) {
                    if let (Ok(a), Ok(b)) =
                        (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
                    {
                        current = Some((a, b - a));
                    }
                }
            } else if first == "Private_Dirty:" || first == "Shared_Dirty:" {
                // Relocated read-only data is dirty: dropping it would put back the unrelocated bytes.
                dirty += parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
            }
        }
        finish(&mut current, dirty);
        out
    }

    extern "C" fn on_signal(_: libc::c_int) {
        // SAFETY: only madvise (async-signal-safe) on ranges written before the handler was installed;
        // errno is put back so the interrupted code never sees ours.
        unsafe {
            let errno = *libc::__errno_location();
            trim_self_unchecked();
            *libc::__errno_location() = errno;
        }
    }

    unsafe fn trim_self_unchecked() {
        let n = COUNT.load(Ordering::Acquire);
        let ranges = &*std::ptr::addr_of!(RANGES);
        for &(start, len) in &ranges[..n] {
            libc::madvise(start as *mut libc::c_void, len, libc::MADV_DONTNEED);
        }
    }

    /// At the start of `main` in every process: remember the ranges and, in helper processes, listen for the
    /// browser's signal. Helper processes started from the zygote inherit both.
    pub fn init(is_browser: bool) {
        let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else {
            return;
        };
        let ranges = clean_ranges(&smaps);
        let n = ranges.len().min(MAX_RANGES);
        // SAFETY: still single-threaded here (start of main), and the handler isn't installed yet.
        unsafe {
            let slot = &mut *std::ptr::addr_of_mut!(RANGES);
            slot[..n].copy_from_slice(&ranges[..n]);
        }
        COUNT.store(n, Ordering::Release);
        if !is_browser {
            // SAFETY: a plain handler for a real-time signal nobody else uses.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal(), &action, std::ptr::null_mut());
            }
        }
    }

    /// Every helper process of this browser: descendants that are Chromium helpers started from this same
    /// program. Sandboxed helpers hide `/proc/<pid>/exe`, so they are recognised by their name and their
    /// `--type=` switch instead.
    fn helpers() -> Vec<i32> {
        let me = std::process::id() as i32;
        let comm =
            |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let own = comm("self");
        let mut parent = std::collections::HashMap::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for entry in dir.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                    continue;
                };
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    // Field 4 (ppid), counted after the ")" that ends the name.
                    if let Some(ppid) = stat
                        .rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                        .and_then(|p| p.parse::<i32>().ok())
                    {
                        parent.insert(pid, ppid);
                    }
                }
            }
        }
        let descends = |mut pid: i32| {
            for _ in 0..16 {
                match parent.get(&pid) {
                    Some(&p) if p == me => return true,
                    Some(&p) if p > 1 => pid = p,
                    _ => return false,
                }
            }
            false
        };
        let is_helper = |pid: i32| {
            // Never signal something else this browser started (a download opener, the Grace engine).
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            !own.is_empty()
                && comm(&pid.to_string()) == own
                && cmdline
                    .split(|&b| b == 0)
                    .any(|arg| arg.starts_with(b"--type="))
        };
        parent
            .keys()
            .copied()
            .filter(|&pid| pid != me && descends(pid) && is_helper(pid))
            .collect()
    }

    pub fn trim() {
        // SAFETY: see trim_self_unchecked; the browser's ranges are its own linked libraries.
        unsafe { trim_self_unchecked() };
        for pid in helpers() {
            // SAFETY: plain kill(2) of our own helper process with a signal it handles.
            unsafe {
                libc::kill(pid, signal());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::clean_ranges;

        #[test]
        fn keeps_only_clean_code_and_read_only_data() {
            let smaps = "\
1000-2000 r--p 00000000 08:01 1 /opt/cc/libcef.so
Rss: 4 kB
Private_Dirty: 0 kB
Shared_Dirty: 0 kB
2000-5000 r-xp 00001000 08:01 1 /opt/cc/libcef.so
Private_Dirty: 0 kB
5000-6000 r--p 00004000 08:01 1 /opt/cc/libcef.so
Private_Dirty: 4 kB
6000-7000 rw-p 00005000 08:01 1 /opt/cc/libcef.so
Private_Dirty: 0 kB
7000-8000 r--s 00000000 08:01 2 /usr/share/fonts/a.ttf
Private_Dirty: 0 kB
8000-9000 r-xp 00000000 00:00 0 [vdso]
9000-a000 r-xp 00000000 08:01 3 /opt/cc/cottoncandy
Shared_Dirty: 0 kB
a000-b000 r--p 00000000 08:01 4 /opt/cc/icudtl.dat
Private_Dirty: 0 kB
";
            assert_eq!(
                clean_ranges(smaps),
                vec![(0x1000, 0x1000), (0x2000, 0x3000), (0x9000, 0x1000)]
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{init, trim};

/// While browsing, code that ran for a while and stopped (a page that finished its scripts, a menu that
/// closed) is given back every 30 seconds too.
const PERIOD_MS: i64 = 30_000;

pub fn start() {
    crate::cefx::on_ui_later(PERIOD_MS, || {
        if crate::shared::settings().performance.trim_code_memory {
            trim();
        }
        start();
    });
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Trims once things have been quiet for a moment: two seconds after the last page finished loading or the
/// last tab closed or went to sleep, so a burst of loads trims once, after the code they ran is done.
pub fn soon() {
    use std::sync::atomic::Ordering;
    if !crate::shared::settings().performance.trim_code_memory {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    crate::cefx::on_ui_later(2_000, move || {
        if GENERATION.load(Ordering::SeqCst) == generation {
            trim();
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub fn init(_is_browser: bool) {}

/// On Windows, shared program code isn't counted against a process (Task Manager shows the private working
/// set), so there is nothing to give back this way.
#[cfg(not(target_os = "linux"))]
pub fn trim() {}
