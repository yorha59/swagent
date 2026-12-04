//! Read-only foreground-application memory inspection (`mem` command family).
//! Strictly read-only: no write or poke path exists on any layer.
use crate::{ffi, log, protocol, util::*};
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering::*},
};
pub const READ_MAX: usize = 4 * 1024 * 1024;
pub const READ_CHUNK: usize = 256 * 1024;
pub const SEND_CHUNK: usize = 64 * 1024;
pub const MAP_MAX_REGIONS: usize = 256;
pub const MAP_MAX_SCAN: usize = 4096;
pub const READ_MAX_SEGMENTS: usize = 1025;
// KERNELRESULT(InvalidAddress): clean end of the debug VA scan.
const INVALID_ADDRESS: u32 = 0xCC01;
// svc::ResultProcessTerminated (kernel desc 520): the target died.
const PROCESS_TERMINATED: u32 = 0x41001;
// Real busy codes from svcDebugActiveProcess: ResultBusy is kernel desc 122
// (0xF401; libnx labels it AlreadyExists) and OwnedByAnotherProcess is desc
// 129 (0x10201). 0x10401 is ResultUnknownThread (desc 130) and is NOT busy.
const BUSY_RCS: [u32; 2] = [0xF401, 0x10201];
// InvalidState / InvalidEnumValue / InvalidHandle from svcDebugActiveProcess.
const REFUSED_RCS: [u32; 3] = [0xFA01, 0xF001, 0xE401];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spec {
    Main(u64),
    Heap(u64),
    Abs(u64),
}
#[derive(Clone, Copy)]
struct MemState {
    attached: bool,
    info: ffi::MemInfo,
}
impl MemState {
    const EMPTY: MemState = MemState {
        attached: false,
        info: ffi::MemInfo {
            pid: 0,
            title_id: 0,
            main_base: 0,
            main_size: 0,
            heap_base: 0,
            heap_size: 0,
            alias_base: 0,
            alias_size: 0,
            aslr_base: 0,
            aslr_size: 0,
            gen: 0,
        },
    };
}
// Lock-free fast filter for the watchdog tick; only set together with MEM_STATE.
static MEM_ATTACHED: AtomicBool = AtomicBool::new(false);
// Only locked for nanosecond-scale struct copies and clears; never held
// across FFI, syscalls, or socket IO.
static MEM_STATE: Lock<MemState> = Lock::new(MemState::EMPTY);

/// Pure parsers (directly unit-testable).
/// `<spec>` accepts `main+0xHEX`, `heap+0xHEX` or `abs:0xHEX` (1-16 hex digits).
pub(crate) fn parse_spec(s: &str) -> Result<Spec> {
    let invalid = || Error("invalid address spec", 0);
    let (kind, rest) = if let Some(r) = s.strip_prefix("main+") {
        (0, r)
    } else if let Some(r) = s.strip_prefix("heap+") {
        (1, r)
    } else if let Some(r) = s.strip_prefix("abs:") {
        (2, r)
    } else {
        return Err(invalid());
    };
    let hex = rest
        .strip_prefix("0x")
        .or_else(|| rest.strip_prefix("0X"))
        .ok_or_else(invalid)?;
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let off = u64::from_str_radix(hex, 16).map_err(|_| invalid())?;
    Ok(match kind {
        0 => Spec::Main(off),
        1 => Spec::Heap(off),
        _ => Spec::Abs(off),
    })
}
/// `<len>` accepts unsigned decimal or `0x`/`0X` hex, 1..=4194304, and is
/// validated before attach state or any allocation.
pub(crate) fn parse_len(s: &str) -> Result<usize> {
    let invalid = || Error("invalid length", 0);
    let n = if let Some(d) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if d.is_empty() || !d.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        u64::from_str_radix(d, 16)
    } else {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse::<u64>()
    }
    .map_err(|_| invalid())?;
    if n == 0 {
        return Err(invalid());
    }
    if n > READ_MAX as u64 {
        return Err(Error("length exceeds limit 4194304", 0));
    }
    Ok(n as usize)
}
/// Readable iff not Unmapped/Reserved/Io and Perm_R is set.
pub(crate) fn is_readable(r: &ffi::MemRegion) -> bool {
    r.kind != 0 && r.kind != 1 && r.kind != 0x10 && (r.perm & 1) != 0
}
fn contains(base: u64, size: u64, addr: u64) -> bool {
    size > 0 && addr >= base && addr - base < size
}
/// Region tag relative to the cached anchors; main wins over the enclosing aslr.
pub(crate) fn classify(r: &ffi::MemRegion, info: &ffi::MemInfo) -> &'static str {
    if contains(info.main_base, info.main_size, r.addr) {
        "main"
    } else if contains(info.heap_base, info.heap_size, r.addr) {
        "heap"
    } else if contains(info.alias_base, info.alias_size, r.addr) {
        "alias"
    } else if contains(info.aslr_base, info.aslr_size, r.addr) {
        "aslr"
    } else {
        "abs"
    }
}
pub(crate) fn format_perm(perm: u32) -> [u8; 3] {
    [
        if perm & 1 != 0 { b'r' } else { b'-' },
        if perm & 2 != 0 { b'w' } else { b'-' },
        if perm & 4 != 0 { b'x' } else { b'-' },
    ]
}
fn state() -> MemState {
    MEM_STATE.with(|s| *s)
}
fn clear_state() {
    MEM_STATE.with(|s| *s = MemState::EMPTY);
    MEM_ATTACHED.store(false, Release);
}
enum Polled {
    Attached,
    Detached,
    Exited,
}
fn finish_poll(attached: u32, exited: u32, gen: u64) -> Polled {
    if exited == 0 {
        return if attached != 0 {
            Polled::Attached
        } else {
            Polled::Detached
        };
    }
    // Only a matching generation may clear state: a concurrent attach that
    // incremented mem_gen must survive this possibly stale notification.
    let cleared = MEM_STATE.with(|s| {
        if s.attached && s.info.gen == gen {
            *s = MemState::EMPTY;
            true
        } else {
            false
        }
    });
    if cleared {
        MEM_ATTACHED.store(false, Release);
        log::add("mem: auto-detached; target process exited");
    }
    Polled::Exited
}
fn poll() -> Polled {
    let (mut attached, mut exited, mut gen) = (0u32, 0u32, 0u64);
    unsafe { ffi::sa_mem_poll(0, &mut attached, &mut exited, &mut gen) };
    finish_poll(attached, exited, gen)
}
fn require_attached() -> Result {
    match poll() {
        Polled::Attached => Ok(()),
        Polled::Exited => Err(Error("target process exited", 0)),
        Polled::Detached => Err(Error("not attached", 0)),
    }
}
fn status_line(id: u64, prefix: &str, info: &ffi::MemInfo) -> Result {
    let mut line = Text::<128>::new();
    let _ = write!(
        line,
        "mem: {} pid={} title={:016x} main=0x{:x} heap=0x{:x}",
        prefix,
        info.pid,
        info.title_id,
        info.main_base,
        info.heap_base
    );
    protocol::reply(id, line.bytes())
}

/// Worker command entry point for all `mem ...` commands.
/// `args` is the trimmed text after `mem`.
pub(crate) fn command(id: u64, args: &str) -> Result {
    let args = args.trim();
    let mut words = args.split_ascii_whitespace();
    let sub = words.next().unwrap_or("");
    match sub {
        "" => {
            if state().attached {
                status_line(id, "attached", &state().info)
            } else {
                protocol::reply(id, b"mem: detached")
            }
        }
        "attach" | "detach" | "map" => {
            if words.next().is_some() {
                return Err(Error("usage: mem [attach|detach|map|read <spec> <len>]", 0));
            }
            match sub {
                "attach" => attach(id),
                "detach" => detach(id),
                _ => map(id),
            }
        }
        "read" => read(id, &mut words),
        _ => Err(Error("usage: mem [attach|detach|map|read <spec> <len>]", 0)),
    }
}
fn attach(id: u64) -> Result {
    let (mut pid, mut title, mut stage) = (0u64, 0u64, 0u32);
    let code = unsafe { ffi::sa_mem_app_pid(&mut pid, &mut title, &mut stage) };
    if code != 0 {
        // A vanished application also releases any handle we still hold for it.
        if stage >= 2 {
            unsafe { ffi::sa_mem_detach() };
            clear_state();
        }
        return Err(if stage == 1 {
            Error("initialize pm:dmnt", code)
        } else {
            Error("no application running", code)
        });
    }
    let mut own_pid = 0;
    rc(
        unsafe { ffi::svcGetProcessId(&mut own_pid, 0xffff8001) },
        "get own pid",
    )?;
    if pid == own_pid {
        return Err(Error("refusing self", 0));
    }
    // Poll any existing handle so an exited target re-attaches cleanly.
    let still_attached = matches!(poll(), Polled::Attached);
    let current = state();
    if still_attached && current.attached && current.info.pid == pid {
        return status_line(id, "ok", &current.info);
    }
    let mut info = ffi::MemInfo::default();
    let mut stage = 0u32;
    let code = unsafe {
        let _operation = crate::budget::Operation::new();
        ffi::sa_mem_attach(pid, &mut info, &mut stage)
    };
    if code != 0 {
        return Err(match stage {
            1 => {
                if code == PROCESS_TERMINATED {
                    // The application died between pm:dmnt and the attach.
                    Error("target process exited", 0)
                } else if BUSY_RCS.contains(&code) {
                    log::add("mem: attach refused; another debugger (dmnt:cht?) holds the process");
                    Error("debugger busy", code)
                } else if REFUSED_RCS.contains(&code) {
                    Error("debug attach refused", code)
                } else {
                    Error("debug attach", code)
                }
            }
            2 => {
                if code == PROCESS_TERMINATED {
                    Error("target process exited", 0)
                } else {
                    // Stage 2 is the drain/continue machinery: report its real
                    // kernel error instead of misreporting it as an exit.
                    Error("continue debug event", code)
                }
            }
            3 => Error("initialize ldr:dmnt", code),
            4 => Error("get module info", code),
            5 => Error("get heap base", code),
            _ => Error("debug attach", code),
        });
    }
    info.title_id = title;
    let fresh = MemState { attached: true, info };
    MEM_STATE.with(|s| *s = fresh);
    MEM_ATTACHED.store(true, Release);
    status_line(id, "ok", &fresh.info)
}
fn detach(id: u64) -> Result {
    poll();
    unsafe { ffi::sa_mem_detach() };
    clear_state();
    protocol::reply(id, b"mem: ok detached")
}
fn map(id: u64) -> Result {
    require_attached()?;
    let info = state().info;
    for (tag, base, size) in [
        ("main", info.main_base, info.main_size),
        ("heap", info.heap_base, info.heap_size),
        ("alias", info.alias_base, info.alias_size),
        ("aslr", info.aslr_base, info.aslr_size),
    ] {
        let mut line = Text::<96>::new();
        let _ = write!(line, "mem: base {} 0x{:016x} 0x{:x}", tag, base, size);
        protocol::reply(id, line.bytes())?;
    }
    let mut addr: u64 = 0;
    let (mut regions, mut queries) = (0usize, 0usize);
    let mut truncated = false;
    loop {
        queries += 1;
        if queries > MAP_MAX_SCAN {
            truncated = true;
            break;
        }
        let mut r = ffi::MemRegion::default();
        let code = unsafe { ffi::sa_mem_query(addr, &mut r) };
        if code != 0 {
            // End of the debug VA space: a clean stop, never an error past zero.
            if code == INVALID_ADDRESS && addr > 0 {
                break;
            }
            if code == PROCESS_TERMINATED {
                poll();
                return Err(Error("target process exited", 0));
            }
            return Err(Error("query memory", code));
        }
        if r.size == 0 {
            break;
        }
        let next = r.addr.wrapping_add(r.size);
        if next <= addr || next <= r.addr {
            break;
        }
        if is_readable(&r) {
            if regions == MAP_MAX_REGIONS {
                truncated = true;
                break;
            }
            let mut line = Text::<96>::new();
            let _ = write!(
                line,
                "mem: region {} 0x{:016x} 0x{:x} {} type=0x{:02x}",
                classify(&r, &info),
                r.addr,
                r.size,
                core::str::from_utf8(&format_perm(r.perm)).unwrap_or("---"),
                r.kind
            );
            protocol::reply(id, line.bytes())?;
            regions += 1;
        }
        addr = next;
        if queries % 64 == 0 {
            crate::budget::progress()?;
        }
    }
    if truncated {
        protocol::reply(id, b"mem: truncated limit=256")?;
    }
    protocol::reply(id, b"mem: end")
}
fn read(id: u64, words: &mut core::str::SplitAsciiWhitespace<'_>) -> Result {
    let usage = Error("usage: mem [attach|detach|map|read <spec> <len>]", 0);
    let spec = parse_spec(words.next().ok_or(usage)?)?;
    let len = parse_len(words.next().ok_or(usage)?)?;
    if words.next().is_some() {
        return Err(usage);
    }
    require_attached()?;
    let info = state().info;
    let base = match spec {
        Spec::Main(off) => {
            if info.main_base == 0 {
                return Err(Error("base address unavailable", 0));
            }
            info.main_base.checked_add(off)
        }
        Spec::Heap(off) => {
            if info.heap_base == 0 {
                return Err(Error("base address unavailable", 0));
            }
            info.heap_base.checked_add(off)
        }
        Spec::Abs(a) => Some(a),
    };
    let addr = base.ok_or(Error("address overflow", 0))?;
    let end = addr.checked_add(len as u64).ok_or(Error("address overflow", 0))?;
    // Query-before-read: strict all-or-nothing, no partial payloads on the wire.
    let mut at = addr;
    let mut segments = 0usize;
    while at < end {
        segments += 1;
        if segments > READ_MAX_SEGMENTS {
            return Err(Error("region too fragmented", 0));
        }
        let mut r = ffi::MemRegion::default();
        let code = unsafe { ffi::sa_mem_query(at, &mut r) };
        if code != 0 {
            if code == PROCESS_TERMINATED {
                poll();
                return Err(Error("target process exited", 0));
            }
            return Err(Error("query memory", code));
        }
        let next = r.addr.wrapping_add(r.size);
        if !is_readable(&r) || r.addr > at || next <= at {
            let mut line = Text::<192>::new();
            let _ = write!(
                line,
                "mem: read rejected addr=0x{:x} type=0x{:02x} perm=0x{:x} size=0x{:x}",
                r.addr, r.kind, r.perm, r.size
            );
            log::add(line.str());
            return Err(Error("unmapped or unreadable", 0));
        }
        at = next;
        if segments % 64 == 0 {
            crate::budget::progress()?;
        }
    }
    let mut buffer = Buffer::new(len)?;
    let mut hash = crate::md5::Md5::new();
    let (mut at, mut offset, mut hashed) = (addr, 0usize, 0usize);
    while at < end {
        let n = ((end - at) as usize).min(READ_CHUNK);
        let chunk = &mut buffer[offset..offset + n];
        let code = unsafe {
            let _operation = crate::budget::Operation::new();
            ffi::sa_mem_read(at, chunk.as_mut_ptr(), n)
        };
        if code != 0 {
            // Auto-detach now if the target died between query and read.
            poll();
            return Err(if code == PROCESS_TERMINATED {
                Error("target process exited", 0)
            } else {
                Error("read memory", code)
            });
        }
        at += n as u64;
        offset += n;
        hash.update(&buffer[offset - n..offset]);
        hashed += n;
        crate::budget::progress()?;
        if hashed / (1024 * 1024) > (hashed - n) / (1024 * 1024) {
            crate::budget::progress()?;
        }
    }
    let digest = hash.finish();
    let mut began = false;
    let result = protocol::stream(id, |send| {
        let mut header = Text::<64>::new();
        let _ = write!(header, "mem: begin {}\r\n", len);
        send(header.bytes())?;
        began = true;
        for chunk in buffer[..].chunks(SEND_CHUNK) {
            send(chunk)?;
        }
        let mut tail = Text::<64>::new();
        let _ = write!(tail, "mem: md5 {}\r\n", digest.str());
        send(tail.bytes())?;
        send(b"mem: end\r\n")
    });
    match result {
        Ok(()) => Ok(()),
        // Nothing reached the wire yet: a normal error line stays coherent.
        Err(e) if !began => Err(e),
        // A half-written binary frame never gains a trailing error line.
        Err(_) => {
            log::add("mem: frame send failed after begin; disconnecting client");
            protocol::disconnect(id);
            Ok(())
        }
    }
}

/// Watchdog non-blocking event poll (called from protocol::watchdog every ~500 ms).
pub(crate) fn watchdog_tick() {
    if !MEM_ATTACHED.load(Acquire) {
        return;
    }
    let (mut attached, mut exited, mut gen) = (0u32, 0u32, 0u64);
    unsafe { ffi::sa_mem_poll(1, &mut attached, &mut exited, &mut gen) };
    if exited != 0 {
        finish_poll(attached, exited, gen);
    }
}

/// Lifecycle cleanup hooks for quit <tid>, kill <pid>, reboot, update.
pub(crate) fn detach_if_pid(pid: u64) {
    let attached = MEM_STATE.with(|s| {
        if s.attached && s.info.pid == pid {
            *s = MemState::EMPTY;
            true
        } else {
            false
        }
    });
    if attached {
        unsafe { ffi::sa_mem_detach() };
        MEM_ATTACHED.store(false, Release);
        log::add("mem: detached before terminating attached process");
    }
}
pub(crate) fn detach_quiet() {
    MEM_STATE.with(|s| *s = MemState::EMPTY);
    MEM_ATTACHED.store(false, Release);
    unsafe { ffi::sa_mem_detach() };
}

#[cfg(test)]
pub(crate) fn test_reset() {
    MEM_STATE.with(|s| *s = MemState::EMPTY);
    MEM_ATTACHED.store(false, Release);
}
