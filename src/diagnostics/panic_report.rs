//! Rust panic diagnostics. This is not a signal handler: it runs before the
//! previous hook, regardless of whether the caller later catches the panic.

use std::{
    backtrace::Backtrace,
    fmt::{self, Write as _},
    ops::Range,
    panic::{self, PanicHookInfo},
    sync::atomic::{AtomicBool, Ordering},
};

use super::{LOGGER, Logger, append};

const TRACE_BYTES: usize = 16 * 1024;

pub(super) fn install() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if let Some(logger) = LOGGER.get() {
            report(logger, info);
        }
        previous(info);
    }));
}

fn report(logger: &Logger, info: &PanicHookInfo<'_>) {
    static TRACING: AtomicBool = AtomicBool::new(false);

    // Never format the payload. It can contain arbitrary application data.
    let thread = thread_label();
    let mut header = format!("Rust panic on {thread}");
    if let Some(location) = info.location() {
        let _ = write!(
            header,
            " at {}:{}:{}",
            source_label(location.file()),
            location.line(),
            location.column()
        );
    }
    // Persist the source location first, before the more expensive symbol lookup.
    persist(logger, &header);
    if TRACING.swap(true, Ordering::Acquire) {
        return;
    }
    let mut trace = Trace(String::new());
    let _ = write!(trace, "{:#}", Backtrace::force_capture());
    let stack = compact_stack(&trace.0, executable_region().as_ref());
    persist(logger, &format!("Backtrace for {thread}:\n{stack}"));
    TRACING.store(false, Ordering::Release);
}

fn persist(logger: &Logger, message: &str) {
    // Do not use emit(), stderr, or wait for the writer: this very thread
    // might have panicked while holding the log lock. Append without rotation
    // in that case. Both messages are independently bounded.
    let guard = logger.write_lock.try_lock();
    append(logger, "ERROR", "panic", message, guard.is_ok());
}

fn source_label(path: &str) -> String {
    let path = path.replace('\\', "/");
    // lib.rs alone is not useful in a stripped binary. Keep Cargo's public
    // package name/version and relative source, not the user or registry ID.
    let registered = path
        .strip_prefix("registry/src/")
        .or_else(|| path.rsplit_once("/registry/src/").map(|(_, tail)| tail))
        .and_then(|tail| tail.split_once('/').map(|(_, package)| package))
        .filter(|package| {
            package.len() <= 160
                && package
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
                && package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./:+".contains(&b))
                && package.split_once('/').is_some_and(|(name, _)| {
                    name.split('-')
                        .any(|part| semver::Version::parse(part).is_ok())
                })
        });
    let name = registered.unwrap_or_else(|| path.rsplit('/').next().unwrap_or("unknown"));
    name[..name.floor_char_boundary(160)].to_owned()
}

#[cfg(target_os = "linux")]
fn thread_label() -> String {
    // The kernel TID can be correlated with the journal. Avoid thread::current()
    // in a panic hook: the thread-local handle can already be destroyed.
    let tid = std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|path| path.file_name()?.to_str()?.parse::<u32>().ok());
    match tid {
        Some(id) if id == std::process::id() => format!("main thread (tid {id})"),
        Some(id) => format!("worker thread (tid {id})"),
        None => "unknown thread".to_owned(),
    }
}

#[cfg(not(target_os = "linux"))]
fn thread_label() -> String {
    format!("thread {:?}", std::thread::current().id())
}

// The stable Backtrace API exposes symbols and instruction pointers together
// only in its full Display format. Bound the formatter as well as the log.
struct Trace(String);

impl fmt::Write for Trace {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let available = (TRACE_BYTES * 2).saturating_sub(self.0.len());
        if text.len() > available {
            self.0
                .push_str(&text[..text.floor_char_boundary(available)]);
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

struct ExecutableRegion {
    addresses: Range<usize>,
    file_offset: usize,
}

impl ExecutableRegion {
    fn offset(&self, instruction: usize) -> Option<usize> {
        if !self.addresses.contains(&instruction) {
            return None;
        }
        self.file_offset
            .checked_add(instruction - self.addresses.start)
    }
}

#[cfg(target_os = "linux")]
fn executable_region() -> Option<ExecutableRegion> {
    use std::io::{BufRead, BufReader};

    // Locate our code segment by a known function. Store only file offsets,
    // never process addresses, library paths or other mappings. This works
    // even when the distributed binary is stripped and relocated by ASLR.
    let anchor = install as *const () as usize;
    let maps = BufReader::new(std::fs::File::open("/proc/self/maps").ok()?);
    maps.lines().map_while(Result::ok).find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (start, end) = fields.next()?.split_once('-')?;
        let addresses =
            usize::from_str_radix(start, 16).ok()?..usize::from_str_radix(end, 16).ok()?;
        if !addresses.contains(&anchor) || !fields.next()?.contains('x') {
            return None;
        }
        let file_offset = usize::from_str_radix(fields.next()?, 16).ok()?;
        Some(ExecutableRegion {
            addresses,
            file_offset,
        })
    })
}

#[cfg(not(target_os = "linux"))]
fn executable_region() -> Option<ExecutableRegion> {
    None
}

fn compact_stack(full: &str, region: Option<&ExecutableRegion>) -> String {
    let mut stack = String::new();
    for line in full.lines() {
        let line = line.trim();
        if let Some(source) = line.strip_prefix("at ") {
            let _ = writeln!(stack, "  at {}", source_label(source));
        } else if let Some((frame, name)) = line.split_once(" - ")
            && let Some((index, address)) = frame.split_once(": ")
            && let Ok(index) = index.parse::<u32>()
        {
            let _ = write!(stack, "{index}: ");
            if let Some(instruction) = address
                .trim_start()
                .strip_prefix("0x")
                .and_then(|hex| usize::from_str_radix(hex, 16).ok())
                && let Some(offset) = region.and_then(|region| region.offset(instruction))
            {
                let _ = write!(stack, "file+0x{offset:x} ");
            }
            if !name.contains(['/', '\\']) {
                stack.push_str(&name[..name.floor_char_boundary(256)]);
            }
            stack.push('\n');
        }
        if stack.len() >= TRACE_BYTES {
            stack.truncate(stack.floor_char_boundary(TRACE_BYTES));
            break;
        }
    }
    if stack.is_empty() {
        stack.push_str("unavailable");
    }
    stack
}

#[cfg(test)]
mod tests {
    use super::{ExecutableRegion, TRACE_BYTES, compact_stack, source_label};

    #[test]
    fn registry_sources_are_identifiable_without_disclosing_build_paths() {
        assert_eq!(
            source_label(
                "/private/build/.cargo/registry/src/index-123/i-slint-renderer-femtovg-1.19.1/lib.rs:204:60"
            ),
            "i-slint-renderer-femtovg-1.19.1/lib.rs:204:60"
        );
        assert_eq!(
            source_label(r"C:\private\registry\src\custom-123\example-0.1.0-alpha\src\core.rs"),
            "example-0.1.0-alpha/src/core.rs"
        );
        for private in [
            "/private/app/src/launch.rs",
            "/private/registry/src/mirror/unknown/project/launch.rs",
            "/private/registry/src/mirror/example-0.1.0/../../private/launch.rs",
        ] {
            assert_eq!(source_label(private), "launch.rs");
        }
    }

    #[test]
    fn stack_contains_only_relative_code_offsets_and_short_bounded_sources() {
        let region = ExecutableRegion {
            addresses: 0x1000..0x2000,
            file_offset: 0x500,
        };
        let frames = "   0:             0x1234 - <unknown>\n 1: 0x3000 - module::worker\n    at /private/project/main.rs:12:1\n";
        let stack = compact_stack(&frames.repeat(500), Some(&region));
        assert!(stack.starts_with("0: file+0x734 <unknown>\n1: module::worker\n  at main.rs:12:1"));
        assert!(!stack.contains("/private"));
        assert!(!stack.contains("0x1234"));
        assert!(!stack.contains("0x3000"));
        assert!(stack.len() <= TRACE_BYTES);
    }
}
