use crate::{
    controller::Controller,
    ffi, http, install,
    io::{self, File, Socket},
    log,
    util::*,
};
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::*},
};
static RETIRING: AtomicBool = AtomicBool::new(false);
static LISTENER: AtomicI32 = AtomicI32::new(-1);
struct Session {
    fd: i32,
    id: u64,
    sending: bool,
    listener_generation: u64,
}
const CLIENTS: usize = 4;
static SESSIONS: [Lock<Session>; CLIENTS] =
    [const { Lock::new(Session { fd: -1, id: 0, sending: false, listener_generation: 0 }) }; CLIENTS];
fn session(id: u64) -> &'static Lock<Session> {
    &SESSIONS[id as usize % CLIENTS]
}
static NEXT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(4);
static CLIENT_READY: [AtomicBool; CLIENTS] = [const { AtomicBool::new(false) }; CLIENTS];
#[derive(Clone, Copy)]
struct Job {
    id: u64,
    line: Text<512>,
    queued_ms: u64,
}
const EMPTY: Job = Job {
    queued_ms: 0,
    id: 0,
    line: Text::new(),
};
struct Queue {
    jobs: [Job; 8],
    head: usize,
    len: usize,
}
impl Queue {
    fn push(&mut self, job: Job) -> bool {
        if self.len == 8 {
            return false;
        }
        let Some(slot) = self.jobs.get_mut((self.head + self.len) % 8) else {
            return false;
        };
        *slot = job;
        self.len += 1;
        true
    }
    fn pop(&mut self) -> Option<Job> {
        if self.len == 0 {
            return None;
        }
        let job = *self.jobs.get(self.head)?;
        self.head = (self.head + 1) % 8;
        self.len -= 1;
        Some(job)
    }
}
pub struct Frame {
    line: Text<512>,
    overflow: bool,
    cr: bool,
}
impl Frame {
    pub fn new() -> Self {
        Self {
            line: Text::new(),
            overflow: false,
            cr: false,
        }
    }
    pub fn feed(&mut self, byte: u8) -> Option<Result<Text<512>>> {
        if self.cr && byte == b'\n' {
            let result = if self.overflow {
                Err(Error("invalid or oversized line", 0))
            } else {
                Ok(self.line)
            };
            *self = Self::new();
            return Some(result);
        }
        if self.cr {
            self.overflow = true;
            self.cr = false;
        }
        if byte == b'\r' {
            self.cr = true;
        } else if byte == b'\n' || byte == 0 || !byte.is_ascii() {
            self.overflow = true;
        } else if self.line.push(&[byte]).is_err() {
            self.overflow = true;
        }
        None
    }
}
static QUEUE: Lock<Queue> = Lock::new(Queue {
    jobs: [EMPTY; 8],
    head: 0,
    len: 0,
});
pub fn retiring() -> bool {
    RETIRING.load(Acquire)
}
// Reserve the per-session output lane under the index lock, then release the
// lock before IO. Disconnect also takes a reservation so fd reuse is safe.
struct SessionIo { id: u64, fd: i32 }
impl SessionIo {
    fn acquire(id: u64) -> Result<Self> {
        let deadline=now_ms()+2000;
        loop {
            let fd=session(id).with(|s| {
                if s.id!=id || s.fd<0 {return Some(-1);}
                if s.sending {return None;}
                s.sending=true; Some(s.fd)
            });
            match fd {
                Some(fd) if fd>=0 => return Ok(Self{id,fd}),
                Some(_) => return Err(Error("client disconnected",0)),
                None => {if now_ms()>=deadline {return Err(Error("session output busy",110));} sleep(1);}
            }
        }
    }
}
impl Drop for SessionIo {
    fn drop(&mut self) {session(self.id).with(|s| {if s.id==self.id {s.sending=false;}});}
}
pub fn reply(id: u64, line: &[u8]) -> Result {
    let lane=SessionIo::acquire(id)?;
    let sock=core::mem::ManuallyDrop::new(Socket::new(lane.fd));
    sock.send(line)?; sock.send(b"\r\n")
}
// One output lane held across a whole binary frame (begin/payload/md5/end).
// Callers write every byte through the provided sender; no text error may
// follow a partial frame, so mid-frame failures close the client instead.
pub(crate) fn stream(id: u64, f: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result) -> Result) -> Result {
    let lane=SessionIo::acquire(id)?;
    let sock=core::mem::ManuallyDrop::new(Socket::new(lane.fd));
    f(&mut |b| sock.send(b))
}

fn error(id: u64, prefix: &str, e: Error) {
    let mut s = Text::<256>::new();
    let _ = write!(s, "{}: error {} rc={}", prefix, e.0, e.1);
    log::add(s.str());
    let _ = reply(id, s.bytes());
}
fn enqueue(id: u64, line: Text<512>) {
    let queued_ms = now_ms();
    let mut trace = Text::<768>::new();
    let _ = write!(trace, "enqueue: id={} uptime_ms={} cmd={}", id, queued_ms, line.str());
    log::add(trace.str());
    let ok = QUEUE.with(|q| q.push(Job { id, line, queued_ms }));
    // Publish the complete job before waking the consumer. Never signal a full queue.
    if ok { unsafe { ffi::sa_jobs_signal(); } }
    if !ok {
        let _ = reply(id, b"error: busy");
    }
}
fn active(id: u64) -> bool {
    session(id).with(|s| s.id == id && s.fd >= 0)
}
#[cfg(test)]
static STOP_WORKER: AtomicBool = AtomicBool::new(false);
pub extern "C" fn worker(_: *mut core::ffi::c_void) {
    log::add("worker: ready");
    let mut controller = Controller::default();
    loop {
        if crate::stopping() { return; }
        if retiring() {
            forever()
        }
        unsafe { ffi::sa_jobs_wait(); }
        if crate::stopping() { return; }
        #[cfg(test)]
        if STOP_WORKER.load(Acquire) { return; }
        controller.reap(active);
        let job = QUEUE.with(Queue::pop);
        if let Some(job) = job {
            let mut trace = Text::<768>::new();
            let _ = write!(trace, "pickup: id={} queue_ms={} cmd={}", job.id, now_ms().saturating_sub(job.queued_ms), job.line.str());
            log::add(trace.str());
            if active(job.id) {
                execute(job, &mut controller)
            }
        }
    }
}
fn title_arg(words: &mut core::str::SplitAsciiWhitespace<'_>) -> Result<u64> {
    let title = words
        .next()
        .ok_or(Error("expected 16-hex-digit title ID", 0))?;
    if title.len() != 16 || !title.bytes().all(|b| b.is_ascii_hexdigit()) || words.next().is_some()
    {
        return Err(Error("expected 16-hex-digit title ID", 0));
    }
    u64::from_str_radix(title, 16).map_err(|_| Error("invalid title ID", 0))
}
fn process_list(pids: &mut [u64; 1024]) -> Result<usize> {
    // Installed libnx has no PM enumeration API. The NPDM allows
    // svcGetProcessList, which includes all resident processes.
    let mut count = 0;
    rc(
        unsafe { ffi::svcGetProcessList(&mut count, pids.as_mut_ptr(), pids.len() as u32) },
        "list processes",
    )?;
    if count < 0 || count as usize > pids.len() {
        return Err(Error("process list exceeds capacity", 0));
    }
    Ok(count as usize)
}
struct Info;
impl Drop for Info {
    fn drop(&mut self) {
        unsafe { ffi::pminfoExit() }
    }
}
fn process_info() -> Result<Info> {
    rc(unsafe { ffi::pminfoInitialize() }, "initialize pm:info")?;
    Ok(Info)
}
fn quit_title(title: u64) -> Result<Option<u64>> {
    let mut pids = [0u64; 1024];
    let count = process_list(&mut pids)?;
    let _info = process_info()?;
    for &pid in &pids[..count] {
        let mut program = 0;
        // Processes can exit between enumeration and lookup, as with ps.
        if unsafe { ffi::pminfoGetProgramId(&mut program, pid) } != 0 || program != title {
            continue;
        }
        let mut own_pid = 0;
        rc(
            unsafe { ffi::svcGetProcessId(&mut own_pid, 0xffff8001) },
            "get own pid",
        )?;
        if pid == own_pid {
            return Err(Error("refusing self", 0));
        }
        crate::mem::detach_if_pid(pid);
        rc(unsafe { ffi::sa_terminate(pid) }, "terminate process")?;
        return Ok(Some(pid));
    }
    Ok(None)
}
pub(crate) struct Settings;
impl Drop for Settings {
    fn drop(&mut self) {
        unsafe { ffi::setsysExit() }
    }
}
static SLEEP_PLANS: Lock<(i32, i32)> = Lock::new((3, 0));
pub(crate) fn format_sleep(settings: &ffi::SleepSettings) -> &'static str {
    match (settings.handheld == 5, settings.console == 5) {
        (true, true) => "off",
        (false, false) => "on",
        _ => "mixed",
    }
}
fn sleep_settings(state: Option<bool>) -> Result<ffi::SleepSettings> {
    rc(unsafe { ffi::setsysInitialize() }, "initialize set:sys")?;
    let _guard = Settings;
    let mut settings = ffi::SleepSettings::default();
    rc(
        unsafe { ffi::setsysGetSleepSettings(&mut settings) },
        "read sleep settings",
    )?;
    if let Some(on) = state {
        SLEEP_PLANS.with(|plans| {
            if (0..5).contains(&settings.handheld) {
                plans.0 = settings.handheld;
            }
            if (0..5).contains(&settings.console) {
                plans.1 = settings.console;
            }
            settings.handheld = if on { plans.0 } else { 5 };
            settings.console = if on { plans.1 } else { 5 };
        });
        rc(
            unsafe { ffi::setsysSetSleepSettings(&settings) },
            "write sleep settings",
        )?;
        rc(
            unsafe { ffi::setsysGetSleepSettings(&mut settings) },
            "read back sleep settings",
        )?;
    }
    Ok(settings)
}
struct JobState {
    id: u64,
    deadline: u64,
    timed_out: bool,
    command: &'static str,
}
static JOB_STATE: Lock<JobState> = Lock::new(JobState {
    id: 0,
    deadline: 0,
    timed_out: false,
    command: "command",
});
pub extern "C" fn watchdog(_: *mut core::ffi::c_void) {
    let mut ticks: u32 = 0;
    while !crate::stopping() {
        crate::log::span_tick();
        check_budget();
        ticks = ticks.wrapping_add(1);
        if ticks % 25 == 0 { crate::mem::watchdog_tick(); }
        sleep(20);
    }
}
pub(crate) fn check_budget() {
    let expired = JOB_STATE.with(|job| {
        if job.deadline == 0 || job.timed_out {
            return None;
        }
        if !crate::budget::expired() {
            return None;
        }
        job.timed_out = true;
        crate::budget::cancel();
        Some((job.id, job.command))
    });
    if let Some((id, command)) = expired {
        log::add("worker: wall-clock budget expired; lane quarantined until return");
        error(
            id,
            command,
            Error("wall-clock budget", 110),
        );
    }
}
fn execute(job: Job, controller: &mut Controller) {
    JOB_STATE.with(|state| {
        crate::budget::begin();
        *state = JobState {
            id: job.id,
            // Nonzero marks an active job; budget owns the progress deadline.
            deadline: 1,
            timed_out: false,
            command: match job.line.str().split_ascii_whitespace().next() { Some("install")=>"install", Some("dump")=>"dump", Some("mem")=>"mem", Some("controller")=>"controller", _=>"command" },
        };
    });
    execute_inner(job, controller);
    JOB_STATE.with(|state| {
        state.deadline = 0;
        crate::budget::end();
    });
}
fn execute_inner(job: Job, controller: &mut Controller) {
    let id = job.id;
    let mut words = job.line.str().split_ascii_whitespace();
    let cmd = words.next().unwrap_or("");
    let result = (|| -> Result {
        match cmd {
            "controller" => match controller.command(id, words, || active(id)) {
                Ok(line) => {
                    if let Err(e) = reply(id, line) {
                        controller.reap(|owner| owner != id);
                        return Err(e);
                    }
                }
                Err(e) if !JOB_STATE.with(|state| state.timed_out) => error(id, cmd, e),
                Err(_) => {}
            },
            "reboot" => {
                if words.next().is_some() { return Err(Error("usage: reboot", 0)); }
                reboot(id, 500, controller)?;
            }
            "update" => {
                let url = words.next().ok_or(Error("usage: update URL", 0))?;
                if words.next().is_some() {
                    return Err(Error("usage: update URL", 0));
                }
                update(id, url, controller)?;
            }
            "wifi" => crate::wifi::command(
                id,
                job.line
                    .str()
                    .trim_start()
                    .strip_prefix("wifi")
                    .unwrap_or("")
                    .trim(),
            )?,
            "power" => {
                // Always queued; telemetry and failures do not enter the ring log.
                let mut s = Text::<256>::new();
                if words.next().is_some() {
                    let _ = s.push(b"power: error usage: power rc=0");
                } else {
                    match crate::power::read() {
                        Ok(value) => s = value,
                        Err(e) => {
                            let _ = write!(s, "power: error {} rc={}", e.0, e.1);
                        }
                    }
                }
                let _ = reply(id, s.bytes());
            }
            "sleep" => {
                let on = match (words.next(), words.next()) {
                    (Some("on"), None) => true,
                    (Some("off"), None) => false,
                    _ => return Err(Error("usage: sleep <on|off>", 0)),
                };
                let settings = sleep_settings(Some(on))?;
                crate::sleep_guard::cancel();
                let mut s = Text::<64>::new();
                let _ = write!(s, "sleep: ok {}", format_sleep(&settings));
                reply(id, s.bytes())?;
            }
            "set" => {
                let key = words.next().ok_or(Error("usage: set KEY", 0))?;
                if words.next().is_some() {
                    return Err(Error("usage: set KEY", 0));
                }
                let mut s = Text::<256>::new();
                if key == "sleep" {
                    let settings = sleep_settings(None)?;
                    let _ = write!(
                        s,
                        "set: sleep {} handheld={} console={}",
                        format_sleep(&settings),
                        settings.handheld,
                        settings.console
                    );
                } else {
                    let code = match key {
                        "firmware" => 0,
                        "hostname" => 1,
                        "serial" => 2,
                        "battery" => 3,
                        "temperature" => 4,
                        _ => return Err(Error("unknown setting key", 0)),
                    };
                    let mut value = [0u8; 128];
                    rc(
                        unsafe { ffi::sa_setting_read(code, value.as_mut_ptr(), value.len()) },
                        "read setting",
                    )?;
                    let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
                    // Keep device-provided strings within one protocol line.
                    for b in &mut value[..end] {
                        if b.is_ascii_control() {
                            *b = b' ';
                        }
                    }
                    let value = core::str::from_utf8(&value[..end])
                        .map_err(|_| Error("invalid setting text", 0))?;
                    let _ = write!(s, "set: {} {}", key, value);
                }
                reply(id, s.bytes())?;
            }
            "launch" | "quit" => {
                let title = title_arg(&mut words)?;
                let mut s = Text::<96>::new();
                if cmd == "launch" {
                    let _ = write!(s, "launch: attempt {:016x}", title);
                    log::add(s.str());
                    s = Text::new();
                    let result = unsafe { ffi::sa_request_launch(title) };
                    if result == 0 {
                        let _ = write!(s, "launch: ok {:016x}", title);
                    } else {
                        let _ = write!(s, "launch: error rc={}", result);
                    }
                } else {
                    match quit_title(title) {
                        Ok(Some(pid)) => {
                            let _ = write!(s, "quit: ok {}", pid);
                        }
                        Ok(None) => {
                            let _ = write!(s, "quit: not running");
                        }
                        Err(Error("refusing self", _)) => {
                            let _ = write!(s, "quit: refusing self");
                        }
                        Err(e) => {
                            let _ = write!(s, "quit: error rc={}", e.1);
                        }
                    }
                }
                log::add(s.str());
                reply(id, s.bytes())?;
            }
            "df" => {
                if words.next().is_some() {
                    return Err(Error("usage: df", 0));
                }
                let (mut total, mut free) = (0i64, 0i64);
                rc(
                    unsafe { ffi::sa_sd_space(&mut total, &mut free) },
                    "get SD space",
                )?;
                let mut s = Text::<192>::new();
                let _ = write!(s, "df: sd total={} free={}", total, free);
                for (label, bytes) in [("total", total), ("free", free)] {
                    // Decimal MB/GB, with two fractional digits and no floating point.
                    let (unit, divisor) = if bytes >= 1_000_000_000 {
                        ("GB", 1_000_000_000)
                    } else {
                        ("MB", 1_000_000)
                    };
                    let _ = write!(
                        s,
                        " {}={}.{:02} {}",
                        label,
                        bytes / divisor,
                        (bytes % divisor) * 100 / divisor,
                        unit
                    );
                }
                reply(id, s.bytes())?;
                reply(id, b"df: end")?;
            }
            "ps" => {
                if words.next().is_some() {
                    return Err(Error("usage: ps", 0));
                }
                let mut pids = [0u64; 1024];
                let count = process_list(&mut pids)?;
                let _info = process_info()?;
                for &pid in pids
                    .get(..count as usize)
                    .ok_or(Error("process list exceeds capacity", 0))?
                {
                    let mut program_id = 0;
                    let result = unsafe { ffi::pminfoGetProgramId(&mut program_id, pid) };
                    let mut s = Text::<64>::new();
                    if result == 0 {
                        let _ = write!(s, "ps: {} {:016x}", pid, program_id);
                    } else {
                        let _ = write!(s, "ps: {} ?", pid);
                    }
                    reply(id, s.bytes())?;
                }
                reply(id, b"ps: end")?;
            }
            "kill" => {
                let pid = words
                    .next()
                    .ok_or(Error("usage: kill PID", 0))?
                    .parse::<u64>()
                    .map_err(|_| Error("invalid pid", 0))?;
                if words.next().is_some() {
                    return Err(Error("usage: kill PID", 0));
                }
                let mut own_pid = 0;
                rc(
                    unsafe { ffi::svcGetProcessId(&mut own_pid, 0xffff8001) },
                    "get own pid",
                )?;
                if pid == own_pid {
                    reply(id, b"kill: refusing self")?;
                } else {
                    crate::mem::detach_if_pid(pid);
                    rc(unsafe { ffi::sa_terminate(pid) }, "terminate process")?;
                    let mut s = Text::<64>::new();
                    let _ = write!(s, "kill: ok {}", pid);
                    reply(id, s.bytes())?;
                }
            }
            "shot" => {
                if words.next().is_some() { return Err(Error("usage: shot", 0)); }
                let mut jpeg = Buffer::new(0x80000)?;
                let (mut size, mut stage) = (0u64, 0u32);
                crate::budget::check()?;
                let result = unsafe {
                    let _operation = crate::budget::Operation::new();
                    ffi::sa_capture_jpeg(jpeg.as_mut_ptr(), jpeg.len(), &mut size, &mut stage)
                };
                rc(result, if stage == 1 { "caps:sc initialize" } else { "caps:sc capture" })?;
                if size < 4 || size > jpeg.len() as u64 {
                    return Err(Error("invalid JPEG size", 0));
                }
                let bytes = &jpeg[..size as usize];
                if !bytes.starts_with(&[0xff, 0xd8]) || !bytes.ends_with(&[0xff, 0xd9]) {
                    return Err(Error("invalid JPEG", 0));
                }
                let mut hash = crate::md5::Md5::new();
                hash.update(bytes);
                // Only touch the fixed whitelist path after capture succeeds.
                crate::files::Vfs::put(&crate::files::Sd, "sdmc:/switch/swagent.jpg", bytes)?;
                let mut line = Text::<96>::new();
                let _ = write!(line, "shot: ok {} md5={}", size, hash.finish().str());
                reply(id, line.bytes())?;
            }
            "hash" => {
                let input = words.next().ok_or(Error("usage: hash SD-PATH", 0))?;
                if words.next().is_some() {
                    return Err(Error("usage: hash SD-PATH", 0));
                }
                let path = crate::files::path(input, false)?;
                let mut chunk = Buffer::new(4 * 1024 * 1024)?;
                let digest = crate::md5::file(path.str(), &mut chunk, 8 * 1024 * 1024 * 1024)?;
                let mut line = Text::<64>::new();
                let _ = write!(line, "hash: md5 {}", digest.str());
                reply(id, line.bytes())?;
            }
            "dump" => {
                let raw = words.next().ok_or(Error("usage: dump TITLEID [PATH]",0))?;
                if raw.len()!=16 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(Error("invalid title ID",0)); }
                let title=u64::from_str_radix(raw,16).map_err(|_| Error("invalid title ID",0))?;
                let output=words.next();
                if words.next().is_some() { return Err(Error("usage: dump TITLEID [PATH]",0)); }
                crate::dump::path(title,output)?;
                reply(id,b"dump: starting")?;
                crate::dump::command(title,output,&mut |line| { let _=reply(id,line.as_bytes()); })?;
            }
            "install" => {
                log::add(job.line.str());
                let url = words
                    .next()
                    .ok_or(Error("usage: install URL [sd|nand] [md5=HEX]", 0))?;
                let storage = match words.next().unwrap_or("sd") {
                    "sd" => 5,
                    "nand" => 4,
                    _ => return Err(Error("destination must be sd or nand", 0)),
                };
                let expected = words.next().map(crate::md5::expected).transpose()?;
                if words.next().is_some() {
                    return Err(Error("too many arguments", 0));
                }
                let title = match install::install_checked(
                    url,
                    storage,
                    expected.as_ref().map(|v| v.str()),
                    &mut |line| {
                        let _ = reply(id, line.as_bytes());
                    },
                ) {
                    Err(Error("hash mismatch", _)) => return Ok(()),
                    other => other?,
                };
                let mut s = Text::<64>::new();
                let _ = write!(s, "install: ok {:016x}", title);
                log::add(s.str());
                reply(id, s.bytes())?;
            }
            "installed" => crate::installed::run(job.line.str(), &mut |line| reply(id,line))?,
            "mem" => crate::mem::command(
                id,
                job.line
                    .str()
                    .trim_start()
                    .strip_prefix("mem")
                    .unwrap_or("")
                    .trim(),
            )?,
            _ => {
                let mut message = Text::<544>::new();
                let _ = write!(message, "error: unknown command: {}", cmd);
                reply(id, message.bytes())?;
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        if !JOB_STATE.with(|state| state.timed_out) {
            error(id, cmd, e)
        }
        while let Some(pending)=QUEUE.with(Queue::pop) {
            error(pending.id,"command",Error("queue cleared after worker error",125));
        }
        log::add("worker: error recovered; queue cleared; backing off");
        sleep(100);
    }
}
const DEST: &str = "sdmc:/atmosphere/contents/430000000000000B/exefs.nsp";
const TMP: &str = "sdmc:/atmosphere/contents/430000000000000B/exefs.nsp.tmp";
const BACKUP: &str = "sdmc:/atmosphere/contents/430000000000000B/exefs.nsp.bak";
pub(crate) fn apply_update(url: &str, controller: &mut Controller) -> Result<u64> {
    let mut chunk = Buffer::new(64 * 1024)?;
    struct Clean;
    impl Drop for Clean {
        fn drop(&mut self) {
            let _ = io::remove(TMP);
        }
    }
    let _clean = Clean;
    log::add("update: downloading");
    let size = http::download(url, TMP, &mut chunk, 50 * 1024 * 1024)?;
    // Small headless builds can be below 100 KiB; validate the container below.
    if size < 16 {
        return Err(Error("update image too small", 0));
    }
    {
        let mut f = File::open(TMP, false)?;
        let p = install::Pfs::open(&mut f)?;
        let (mut nso, mut npdm) = (false, false);
        for i in 0..p.count {
            let e = p.entry(i)?;
            if e.name == "main" {
                if e.size < 0x100 {
                    return Err(Error("short update NSO", 0));
                }
                let mut magic = [0; 4];
                f.read(e.off, &mut magic)?;
                nso = &magic == b"NSO0";
            }
            if e.name == "main.npdm" {
                if e.size < 0x80 {
                    return Err(Error("short update NPDM", 0));
                }
                let mut h = [0; 0x80];
                f.read(e.off, &mut h)?;
                if &h[..4] != b"META" {
                    return Err(Error("invalid NPDM magic", 0));
                }
                let at = le32(&h[0x70..])? as u64;
                if at + 0x20 > e.size {
                    return Err(Error("invalid NPDM ACI offset", 0));
                }
                let mut aci = [0; 0x20];
                f.read(e.off + at, &mut aci)?;
                npdm = &aci[..4] == b"ACI0" && le64(&aci[0x10..])? == 0x430000000000000b;
            }
        }
        if !nso || !npdm {
            return Err(Error("update must contain main and matching NPDM", 0));
        }
    }
    // Keep a recoverable previous image until launch succeeds.
    let _ = io::remove(BACKUP);
    io::rename(DEST, BACKUP)?;
    if let Err(e) = io::rename(TMP, DEST) {
        let _ = io::rename(BACKUP, DEST);
        return Err(e);
    }
    controller.reset_quiet();
    let mut pid = 0;
    let launch = unsafe { ffi::sa_launch(&mut pid) };
    if launch != 0 {
        let _ = io::remove(DEST);
        let _ = io::rename(BACKUP, DEST);
        return Err(Error("launch replacement", launch));
    }
    Ok(pid)
}
fn reboot(id: u64, delay_ms: u64, controller: &mut Controller) -> Result {
    rc(unsafe { ffi::sa_reboot_log() }, "persist reboot request")?;
    controller.reset_quiet();
    // Receipt confirms acceptance; the actual bpc request happens after EOF.
    let _ = reply(id, b"reboot: ok");
    disconnect(id);
    sleep(delay_ms);
    crate::mem::detach_quiet();
    let result = unsafe { ffi::sa_reboot() };
    let mut line = Text::<128>::new();
    let _ = write!(line, "reboot: bpc returned rc={result}");
    log::add(line.str());
    Ok(())
}

fn update(id: u64, url: &str, controller: &mut Controller) -> Result {
    apply_update(url, controller)?;
    crate::mem::detach_quiet();
    RETIRING.store(true, Release);
    // Listener owner observes RETIRING and releases its own descriptor.
    let _ = reply(id, b"update: ok");
    disconnect(id);
    sleep(500);
    loop {
        let mut pid = 0;
        // libnx CUR_PROCESS_HANDLE: query our PID, never the replacement's PID.
        let mut rc = unsafe { ffi::svcGetProcessId(&mut pid, 0xffff8001) };
        if rc == 0 {
            let mut line = Text::<192>::new();
            let _ = write!(line, "update: retiring, terminating self pid={pid}");
            log::add(line.str());
            rc = unsafe { ffi::sa_terminate(pid) };
        }
        // A successful self-termination does not return. Retry PM failures
        // rather than leaving another permanently resident retired instance.
        let mut line = Text::<192>::new();
        let _ = write!(line, "update: self termination returned rc={rc}; retrying");
        log::add(line.str());
        sleep(1000);
    }
}
pub(crate) fn disconnect(id: u64) {
    loop {
        let fd=session(id).with(|s| {
            if s.id!=id || s.fd<0 {return Some(-1);}
            if s.sending {return None;}
            let fd=s.fd; s.fd=-1; Some(fd)
        });
        match fd {
            Some(fd) => {
                if fd >= 0 {
                    // The worker also consumes this wake with an empty queue.
                    unsafe { ffi::sa_jobs_signal(); ffi::shutdown(fd, 2); ffi::close(fd); }
                }
                return;
            }
            None => sleep(1),
        }
    }
}
// Pure formatter; u128 arithmetic keeps percentages safe for every u64 input.
pub(crate) fn format_status(phase: u8, rx: u64, total: u64) -> Text<128> {
    let name = match phase {
        1 => "downloading",
        2 => "writing",
        3 => "done",
        4 => "error",
        _ => "idle",
    };
    let mut s = Text::new();
    let _ = write!(s, "status: {} rx={} total={}", name, rx, total);
    if total > 0 {
        let tenths = rx as u128 * 1000 / total as u128;
        let _ = write!(s, " pct={}.{}", tenths / 10, tenths % 10);
    }
    s
}
fn receive(id: u64, line: Text<512>) {
    let mut words = line.str().split_ascii_whitespace();
    match words.next() {
        Some("log") => {
            let count=words.next().unwrap_or("100").parse::<usize>();
            match count {
                Ok(n) if words.next().is_none() => {
                    let _=reply(id,b"log: ring");
                    log::dump(n,|p| { let _=reply(id,p); });
                    let _=reply(id,b"log: file /switch/swagent.log tail");
                    log::file_tail(|p| { let _=reply(id,p); });
                    let _=reply(id,b"log: end");
                }
                _ => { let _=reply(id,b"log: error invalid arguments rc=0"); }
            }
            return;
        }
        Some("ping") if words.next().is_none() => {
            if reply(id, b"pong").is_ok() {
                let generation = RECOVERY.with(|r| r.generation);
                let accepted_generation = session(id).with(|s| s.listener_generation);
                if accepted_generation == generation && HEALTH_GENERATION.swap(generation, AcqRel) != generation {
                    let mut line = Text::<256>::new();
                    let _ = write!(line, "listener event=application-reply generation={generation} uptime_ms={} health=reply-sent peer_receipt=unverified", now_ms());
                    log::add(line.str());
                }
            }
            return;
        }
        Some("status") if words.next().is_none() => {
            let (phase, rx, total) = install::progress();
            let s = format_status(phase, rx, total);
            let _ = reply(id, s.bytes());
            return;
        }
        Some("version") if words.next().is_none() => {
            let mut s = Text::<64>::new();
            let _ = write!(s, "{} {}", crate::version(), if crate::is_nro() { "nro" } else { "sys" });
            let _ = reply(id, s.bytes());
            return;
        }
        Some("quit") if words.next().is_none() => {
            let _ = reply(id, b"quit: ok");
            disconnect(id);
            return;
        }
        _ => {}
    }
    // Every non-fast-path command reaches the worker, including unknown names.
    // Do not gate this on a worker-command allowlist: dispatch errors need a
    // visible enqueue trace and a worker reply too.
    enqueue(id, line);
}
fn file_reply(id: u64, cmd: &str, path: &str, body: &[u8]) {
    let _=(|| -> Result {
        let lane=SessionIo::acquire(id)?;
        let sock=core::mem::ManuallyDrop::new(Socket::new(lane.fd));
        crate::files::run(&crate::files::Sd,cmd,path,body,&mut |b|sock.send(b))
    })();
}
const PUT_LIMIT: u64 = crate::files::PUT_MAX as u64;
struct Upload {
    path: Text<768>,
    file: Option<File>,
    bytes: [u8; 512],
    buffered: usize,
    used: u64,
    size: u64,
    complete: bool,
}
impl Upload {
    fn push(&mut self, byte: u8) -> Result<bool> {
        self.bytes[self.buffered] = byte;
        self.buffered += 1;
        self.used += 1;
        if self.buffered == self.bytes.len() || self.used == self.size {
            self.file.as_mut().unwrap().write(
                self.used - self.buffered as u64,
                &self.bytes[..self.buffered],
            )?;
            self.buffered = 0;
        }
        if self.used == self.size {
            self.file.as_mut().unwrap().flush()?;
            self.file.take();
            self.complete = true;
        }
        Ok(self.complete)
    }
}
impl Drop for Upload {
    fn drop(&mut self) {
        self.file.take();
        if !self.complete {
            let _ = io::remove(self.path.str());
        }
    }
}
fn put_size(input: &str) -> Result<u64> {
    let n = input.parse::<u64>().map_err(|_| Error("usage", 0))?;
    if n > PUT_LIMIT {
        return Err(Error("size limit", PUT_LIMIT as u32));
    }
    Ok(n)
}
fn file_error(id: u64, cmd: &str, e: Error) {
    let mut msg = Text::<128>::new();
    let _ = write!(msg, "{}: error {}", cmd, e.0);
    if e.0 == "size limit" {
        let _ = write!(msg, " {}", e.1);
    }
    let _ = reply(id, msg.bytes());
}
fn file_line(id: u64, line: &str) -> Result<Option<Upload>> {
    let mut words = line.split_ascii_whitespace();
    let cmd = words.next().unwrap_or("");
    let Some(path) = words.next() else {
        return Err(Error("usage", 0));
    };
    if cmd == "tail" {
        let n = words.next().map(|v| v.parse::<usize>().map_err(|_| Error("usage", 0)))
            .transpose()?.unwrap_or(40);
        if words.next().is_some() { return Err(Error("usage", 0)); }
        let lane=SessionIo::acquire(id)?;
        let sock=core::mem::ManuallyDrop::new(Socket::new(lane.fd));
        crate::files::tail(path,n,&mut |bytes|sock.send(bytes))?;
        return Ok(None);
    }
    if cmd == "put" {
        // Invalid uploads close the connection: their unconsumed body must never
        // be interpreted as commands.
        let n = put_size(words.next().ok_or(Error("usage", 0))?)?;
        if words.next().is_some() {
            return Err(Error("usage", 0));
        }
        let p = crate::files::path(path, true)?;
        let mut upload = Upload {
            file: Some(File::open(p.str(), true)?),
            path: p,
            bytes: [0; 512],
            buffered: 0,
            used: 0,
            size: n,
            complete: false,
        };
        if n == 0 {
            upload.file.as_mut().unwrap().flush()?;
            upload.file.take();
            upload.complete = true;
            reply(id, b"put: ok 0")?;
            return Ok(None);
        }
        Ok(Some(upload))
    } else {
        if words.next().is_some() {
            return Err(Error("usage", 0));
        }
        file_reply(id, cmd, path, &[]);
        Ok(None)
    }
}
// Persistent client lanes: no per-connection allocation or unreaped threads.
// The accept thread never reads commands or touches a file.
pub extern "C" fn client_worker(arg: *mut core::ffi::c_void) {
    let slot = arg as usize;
    while !crate::stopping() {
        if !CLIENT_READY[slot].load(Acquire) {
            sleep(5);
            continue;
        }
        let (fd, id) = SESSIONS[slot].with(|s| (s.fd, s.id));
        client_loop(fd, id);
        CLIENT_READY[slot].store(false, Release);
    }
}
fn client_loop(fd: i32, id: u64) { client_loop_timeout(fd, id, 60_000); }
fn client_loop_timeout(fd: i32, id: u64, command_timeout: u64) {
    let mut frame = Frame::new();
    let mut upload: Option<Upload> = None;
    let mut last_input = now_ms();
    let mut command_started = last_input;
    struct Connection(u64);
    impl Drop for Connection { fn drop(&mut self) { disconnect(self.0); } }
    let _connection = Connection(id);
    'client: loop {
        if crate::stopping() { break; }
        if upload.is_none() && now_ms().saturating_sub(command_started) >= command_timeout {
            log::add("client: command deadline expired; disconnecting");
            break;
        }
        if upload.is_some() && now_ms() - last_input >= 30_000 {
            let _ = reply(id, b"put: error timeout/short read");
            break;
        }
        let mut input = [0; 512];
        // Every body receive is bounded, independently of header framing.
        unsafe {
            ffi::sa_timeout(fd, if upload.is_some() { 30 } else { 2 });
        }
        let n = unsafe { ffi::sa_recv(fd, input.as_mut_ptr(), input.len(), 0) };
        if n == 0 {
            if upload.is_some() {
                let _ = reply(id, b"put: error timeout/short read");
            }
            break;
        }
        if crate::net::pending() {
            break;
        }
        if n < 0 {
            let e = unsafe { ffi::sa_errno() };
            if crate::net::transient(e) {
                sleep(10);
                continue;
            }
            log::add("client: receive failed");
            break;
        }
        let Some(input) = input.get(..n as usize) else {
            break;
        };
        last_input = now_ms();
        for byte in input {
            if let Some(u) = upload.as_mut() {
                match u.push(*byte) {
                    Ok(true) => {
                        let mut msg = Text::<64>::new();
                        let _ = write!(msg, "put: ok {}", u.used);
                        let _ = reply(id, msg.bytes());
                        upload = None;
                        command_started = now_ms();
                    }
                    Ok(false) => {}
                    Err(e) => {
                        file_error(id, "put", e);
                        break 'client;
                    }
                }
                continue;
            }
            if let Some(result) = frame.feed(*byte) {
                command_started = now_ms();
                match result {
                    Ok(line) if line.len > 0 => {
                        let cmd = line.str().split_ascii_whitespace().next().unwrap_or("");
                        if matches!(cmd, "put" | "cat" | "tail" | "ls" | "mkdir" | "rm") {
                            match file_line(id, line.str()) {
                                Ok(u) => upload = u,
                                Err(e) => {
                                    file_error(id, cmd, e);
                                    if cmd == "put" {
                                        break 'client;
                                    }
                                }
                            }
                        } else {
                            receive(id, line);
                        }
                    }
                    Err(_) => {
                        let _ = reply(id, b"error: invalid or oversized line");
                    }
                    _ => {}
                }
            }
            if retiring() || session(id).with(|s| s.id != id || s.fd < 0) {
                break 'client;
            }
        }
    }
    drop(upload); // Close and delete partial uploads before accepting another client.
    log::add("client disconnected");
}
fn admit(fd: i32) -> bool {
    for slot in 0..CLIENTS {
        if CLIENT_READY[slot].load(Acquire) {
            continue;
        }
        let id = NEXT_ID.fetch_add(CLIENTS as u64, AcqRel) + slot as u64;
        SESSIONS[slot].with(|s| {
            s.fd = fd;
            s.id = id;
            s.listener_generation = RECOVERY.with(|r| r.generation);
        });
        CLIENT_READY[slot].store(true, Release);
        log::add("client connected");
        return true;
    }
    false
}
fn listener_step(server: i32) -> bool {
    let fd = unsafe { ffi::sa_accept(server) };
    if fd < 0 {
        let e = unsafe { ffi::sa_errno() };
        if crate::net::transient(e) {
            sleep(20);
            return true;
        }
        let mut line = Text::<96>::new();
        let _ = write!(line, "listener: accept failed errno={e}; recreating");
        log::add(line.str());
        let generation = RECOVERY.with(|r| r.generation);
        request_rebuild_error(generation, -e, "accept-error", now_ms());
        return false;
    }
    unsafe {
        ffi::sa_timeout(fd, 2);
    }
    let socket = Socket::new(fd);
    if admit(fd) {
        // Ownership transfers to the session's Connection guard.
        core::mem::forget(socket);
    } else {
        // Capacity is fixed. The unadmitted socket closes through Drop.
        unsafe { ffi::sa_send(fd, b"error: busy\r\n".as_ptr(), 13, 0); }
        log::add("listener: client capacity reached");
    }
    true
}
fn next_listener_delay(delay: u64) -> u64 { delay.saturating_mul(2).min(30_000) }
static LISTENER_DELAY: AtomicU64 = AtomicU64::new(250);
static LISTENER_BEAT: AtomicU64 = AtomicU64::new(0);
// This mailbox contains metadata only. The watchdog never calls a socket API.
#[derive(Clone, Copy)]
struct Recovery {
    generation: u64,
    requested: u64,
    target: u64,
    handled: u64,
    reason: &'static str,
    uptime: u64,
    rc: i32,
}
impl Recovery {
    const fn new() -> Self { Self { generation: 0, requested: 0, target: 0, handled: 0, reason: "startup", uptime: 0, rc: 0 } }
    fn request(&mut self, generation: u64, reason: &'static str, uptime: u64) -> bool {
        if generation != self.generation { return false; }
        self.requested += 1;
        self.target = generation;
        self.reason = reason;
        self.uptime = uptime;
        true
    }
    fn take(&mut self) -> Option<Self> {
        if self.requested == self.handled { return None; }
        let request = *self;
        self.handled = self.requested;
        if request.target != self.generation { return None; }
        Some(request)
    }
}
static HEALTH_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);
static RECOVERY: Lock<Recovery> = Lock::new(Recovery::new());
fn request_rebuild_error(generation: u64, rc: i32, reason: &'static str, now: u64) {
    let accepted = RECOVERY.with(|r| { let accepted=r.request(generation, reason, now); if accepted {r.rc=rc;} accepted });
    if accepted { recovery_log("request", reason, generation, generation, LISTENER.load(Acquire), now, rc); }
}
fn request_rebuild(generation: u64, reason: &'static str, now: u64) {
    request_rebuild_error(generation, 0, reason, now);
}
fn recovery_log(event: &str, reason: &str, old: u64, new: u64, fd: i32, requested: u64, rc: i32) {
    let mut line = Text::<512>::new();
    let _ = write!(line, "listener event={event} reason={reason} rc={rc} errno={} old_generation={old} new_generation={new} fd={fd} request_uptime_ms={requested} handled_uptime_ms={} health=unverified", if rc<0 {-rc} else {0}, now_ms());
    log::add(line.str());
}
pub(crate) fn listener_check(now: u64) {
    if retiring() { return; }
    let generation = RECOVERY.with(|r| r.generation);
    if LISTENER.load(Acquire) >= 0 && now.saturating_sub(LISTENER_BEAT.load(Acquire)) >= 60_000 {
        request_rebuild(generation, "watchdog-stale", now);
    }
}
pub extern "C" fn listener_watchdog(_: *mut core::ffi::c_void) {
    while !crate::stopping() {
        sleep(30_000);
        crate::heartbeat::check();
        listener_check(now_ms());
    }
}
fn serve_step(server: &mut i32) {
    LISTENER_BEAT.store(now_ms(), Release);
    let health = if *server >= 0 { unsafe { ffi::sa_listener_health(*server, 0) } } else {0};
    if health != 0 {
        let generation = RECOVERY.with(|r| r.generation);
        request_rebuild_error(generation, health, "owner-network-health", now_ms());
    }
    if let Some(request) = RECOVERY.with(|r| r.take()) {
        LISTENER.store(-1, Release);
        recovery_log("process", request.reason, request.generation, request.generation + 1, *server, request.uptime, request.rc);
        if *server >= 0 { unsafe { ffi::sa_listener_close(*server); } }
        *server = -1;
    }
    if *server < 0 {
        let attempt = RECOVERY.with(|r| { let old=*r; r.generation+=1; (old, r.generation) });
        unsafe { ffi::sa_listener_context(attempt.0.generation, attempt.1, attempt.0.uptime); }
        *server = unsafe { ffi::sa_listen() };
        recovery_log(if *server<0 {"rebuild-failed"} else {"rebuild-success"}, attempt.0.reason, attempt.0.generation, attempt.1, *server, attempt.0.uptime, if *server<0 {*server} else {0});
        if *server < 0 {
            let mut line = Text::<96>::new();
            let _ = write!(line, "listener: listen failed errno={}; retrying", -*server);
            log::add(line.str());
            let delay = LISTENER_DELAY.load(Relaxed).max(if crate::is_nro() { 5000 } else { 250 });
            // Preserve NRO's five-second initial bind retry and poll shutdown.
            let mut remaining = delay;
            while remaining > 0 {
                if crate::stopping() { return; }
                let step = remaining.min(100);
                sleep(step);
                remaining -= step;
            }
            LISTENER_DELAY.store(next_listener_delay(delay), Relaxed);
            return;
        }
        LISTENER_DELAY.store(250, Relaxed);
        LISTENER.store(*server, Release);
        log::add("listening :6000");
    }
    if !listener_step(*server) {
        LISTENER.store(-1, Release);
        unsafe {
            ffi::sa_listener_close(*server);
        }
        *server = -1;
        sleep(100);
    }
}
pub fn serve() {
    let mut server = -1;
    loop {
        if crate::stopping() {
            LISTENER.store(-1, Release);
            if server >= 0 { unsafe { ffi::sa_listener_close(server); } }
            return;
        }
        if retiring() {
            LISTENER.store(-1, Release);
            if server >= 0 { unsafe { ffi::sa_listener_close(server); } }
            forever()
        }
        serve_step(&mut server);
    }
}

#[cfg(test)]
pub fn test_queue() {
    let mut q = Queue {
        jobs: [EMPTY; 8],
        head: 0,
        len: 0,
    };
    for id in 1..=8 {
        assert!(q.push(Job {
            id,
            queued_ms: 0,
            line: Text::new()
        }));
    }
    assert!(!q.push(EMPTY));
    for id in 1..=4 {
        assert_eq!(q.pop().unwrap().id, id);
    }
    for id in 9..=12 {
        assert!(q.push(Job {
            id,
            queued_ms: 0,
            line: Text::new()
        }));
    }
    for id in 5..=12 {
        assert_eq!(q.pop().unwrap().id, id);
    }
    assert!(q.pop().is_none());
}

#[cfg(test)]
pub fn test_session(fd: i32) {
    let id = 42;
    session(id).with(|s| {
        s.fd = fd;
        s.id = 42;
    });
    QUEUE.with(|q| {
        q.head = 0;
        q.len = 0;
    });
}
#[cfg(test)]
pub fn test_receive(s: &str) {
    let mut line = Text::new();
    line.push(s.as_bytes()).unwrap();
    receive(42, line);
}
#[cfg(test)]
pub fn test_run_one() {
    if let Some(job) = QUEUE.with(Queue::pop) {
        execute(job, &mut Controller::default())
    }
}

#[cfg(test)]
pub fn test_install_error(e: Error) {
    error(42, "install", e);
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    #[test]
    fn rejects_oversized_put_before_open_or_allocation() {
        assert_eq!(put_size("4194304"), Ok(PUT_LIMIT));
        for n in ["4194305", "2147483648", "18446744073709551615"] {
            assert!(matches!(
                file_line(0, &std::format!("put switch/test {n}")),
                Err(Error("size limit", 4194304))
            ));
        }
    }
    #[test]
    fn partial_upload_is_deleted() {
        let path =
            std::env::temp_dir().join(std::format!("swagent-partial-{}", std::process::id()));
        let mut p = Text::new();
        p.push(path.to_str().unwrap().as_bytes()).unwrap();
        let mut u = Upload {
            file: Some(File::open(p.str(), true).unwrap()),
            path: p,
            bytes: [0; 512],
            buffered: 0,
            used: 0,
            size: 1024,
            complete: false,
        };
        for _ in 0..512 {
            assert!(!u.push(1).unwrap());
        }
        assert!(path.exists());
        drop(u);
        assert!(!path.exists());
    }
}

#[cfg(test)]
pub fn test_file_line(line: &str) {
    if let Err(e) = file_line(42, line) {
        file_error(42, line.split_ascii_whitespace().next().unwrap_or(""), e);
    }
}

#[cfg(test)]
pub fn test_listener_step(fd: i32) -> bool {
    listener_step(fd)
}
#[cfg(test)]
pub fn test_client_once(slot: usize) {
    assert!(CLIENT_READY[slot].load(Acquire));
    let (fd, id) = SESSIONS[slot].with(|s| (s.fd, s.id));
    client_loop(fd, id);
    CLIENT_READY[slot].store(false, Release);
}

#[cfg(test)]
pub fn test_serve_step(server: &mut i32) {
    serve_step(server);
}

#[cfg(test)]
pub fn test_worker_start() {
    STOP_WORKER.store(false, Release);
    unsafe { ffi::sa_jobs_init(); }
}
#[cfg(test)]
pub fn test_worker_stop() {
    STOP_WORKER.store(true, Release);
    unsafe { ffi::sa_jobs_signal(); }
}

#[cfg(test)]
pub fn test_client_timeout(slot: usize, timeout: u64) {
    let (fd,id) = SESSIONS[slot].with(|s| (s.fd,s.id));
    client_loop_timeout(fd,id,timeout);
    CLIENT_READY[slot].store(false,Release);
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn recovery_epochs_coalesce_reject_stale_and_preserve_inflight_request() {
        let mut r = Recovery::new();
        assert!(r.take().is_none());
        assert!(r.request(0, "watchdog-stale", 10));
        assert!(r.request(0, "accept-error", 11));
        let request = r.take().unwrap();
        assert_eq!(request.requested, 2);
        assert_eq!(request.uptime, 11);
        assert_eq!(request.reason, "accept-error");
        assert!(r.take().is_none());
        // Begin rebuilding. A delayed observation of the old listener is rejected.
        r.generation += 1;
        assert!(!r.request(0, "stale-observer", 12));
        // A new request published during bind/listen survives completion.
        assert!(r.request(1, "during-rebuild", 13));
        assert_eq!(r.take().unwrap().target, 1);
        r.generation += 1;
        assert!(r.take().is_none());
        // A request racing just before generation changes cannot close the new fd.
        assert!(r.request(2, "before-build", 14));
        r.generation += 1;
        assert!(r.take().is_none());
        assert!(!r.request(2, "delayed-old-request", 15));
        assert!(r.request(3, "new-generation", 16));
        assert_eq!(r.take().unwrap().uptime, 16);
    }
    #[test]
    fn retry_backoff_is_bounded_and_never_spins() {
        let mut delay = 250;
        for expected in [500,1000,2000,4000,8000,16000,30000,30000] {
            delay = next_listener_delay(delay);
            assert_eq!(delay, expected);
        }
        assert_eq!(next_listener_delay(u64::MAX), 30000);
    }
}

#[cfg(test)]
pub fn test_recovery_snapshot() -> (u64, u64, u64, u64) {
    RECOVERY.with(|r| (r.generation,r.requested,r.handled,LISTENER_DELAY.load(Relaxed)))
}
#[cfg(test)]
pub fn test_rebuild_request(generation: u64) { request_rebuild(generation,"host-test",now_ms()); }

#[cfg(test)]
pub fn test_ping_generation(generation:u64) {
    session(42).with(|s|s.listener_generation=generation);
    let mut line=Text::new();line.push(b"ping").unwrap();receive(42,line);
}
