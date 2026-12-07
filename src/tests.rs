use super::*;
use std::{
    io::{Read, Write},
    sync::Mutex,
};
use util::Error;
static SERIAL: Mutex<()> = Mutex::new(());
extern "C" {
    fn host_close(fd: i32) -> i32;
    fn host_reset(fail: u32);
    fn host_stat(n: u32) -> u32;
    fn host_launch_result(rc: u32);
    fn host_process_reset(fail: u32);
    fn host_process_stat(n: u32) -> u32;
    fn host_pad_reset();
    fn host_pad_fail(open: u32, set: u32, mask: u64);
    fn host_pad_count() -> i32;
    fn host_pad_connected() -> i32;
    fn host_pad_event(index: i32) -> u64;
    fn host_mem_reset();
    fn host_mem_set_app(pid: u64, title_id: u64, rc: u32, stage: u32);
    fn host_mem_set_attach_fault(rc: u32, stage: u32);
    fn host_mem_set_bases(
        main_b: u64,
        main_s: u64,
        heap_b: u64,
        heap_s: u64,
        alias_b: u64,
        alias_s: u64,
        aslr_b: u64,
        aslr_s: u64,
    );
    fn host_mem_add_region(addr: u64, size: u64, kind: u32, perm: u32);
    fn host_mem_set_read_fault(rc: u32, after_calls: u32);
    fn host_mem_set_query_fault(rc: u32, after_calls: u32);
    fn host_mem_trigger_exit(pending: i32);
    fn host_mem_set_try_busy(busy: i32);
    fn host_mem_set_attach_exit(exit: u32);
    fn host_mem_set_threads(threads: u32);
    fn host_mem_set_busy_race(races: u32);
    fn host_mem_queue_event(kind: u32, flags: u32, exc: u32);
    fn host_mem_stat(which: u32) -> u32;
}
/// Bounded convergence wait: the event pump drains events and closes handles
/// asynchronously, so tests wait for the observable end state, never skip.
fn wait_for(deadline_ms: u64, converged: impl Fn() -> bool) -> bool {
    for _ in 0..deadline_ms {
        if converged() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    converged()
}
fn server(body: Vec<u8>, chunked: bool, truncate: bool) -> (String, std::thread::JoinHandle<()>) {
    let listener = test_transport::HttpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut b = [0];
            socket.read_exact(&mut b).unwrap();
            request.push(b[0]);
        }
        if chunked {
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
            )
            .unwrap();
            for part in body.chunks(117) {
                write!(socket, "{:x};foo=bar\r\n", part.len()).unwrap();
                socket.write_all(part).unwrap();
                socket.write_all(b"\r\n").unwrap();
            }
            socket
                .write_all(if truncate {
                    b"0\r\n"
                } else {
                    b"0\r\nX-Test: yes\r\n\r\n"
                })
                .unwrap();
        } else {
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                body.len() + truncate as usize
            )
            .unwrap();
            socket.write_all(&body).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/test.nsp"), handle)
}
fn setup() {
    std::fs::create_dir_all("build/host-sd/switch").unwrap();
}
#[test]
fn url_validation() {
    let u = http::parse("http://example.com:8000/a?b=c").unwrap();
    assert_eq!(u.host.str(), "example.com");
    assert_eq!(u.port.str(), "8000");
    assert_eq!(u.path.str(), "/a?b=c");
    for u in [
        "https://host/a",
        "http://",
        "http://h:0/a",
        "http://h:99999/a",
        "http://user@host/a",
        "http://host/\r\nInjected: x",
    ] {
        assert!(http::parse(u).is_err(), "{u}");
    }
}
#[test]
fn framing_fragmentation_overflow_recovery() {
    let mut f = protocol::Frame::new();
    let mut lines = Vec::new();
    for b in b"ping\r\nversion\r\n" {
        if let Some(l) = f.feed(*b) {
            lines.push(l.unwrap().str().to_string())
        }
    }
    assert_eq!(lines, ["ping", "version"]);
    for _ in 0..600 {
        assert!(f.feed(b'x').is_none())
    }
    assert!(f.feed(b'\r').is_none());
    assert!(f.feed(b'\n').unwrap().is_err());
    for b in b"ping\r" {
        assert!(f.feed(*b).is_none())
    }
    assert_eq!(f.feed(b'\n').unwrap().unwrap().str(), "ping");
    for b in b"p\nng\r" {
        f.feed(*b);
    }
    assert!(f.feed(b'\n').unwrap().is_err());
}
#[test]
fn bounded_queue_fifo() {
    protocol::test_queue();
}
#[test]
fn process_commands_queue_self_guard_and_errors() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (fail, command, expected, terminated, exits) in [
        (
            0,
            "ps",
            "ps: 123 0100123400000000\r\nps: 456 430000000000000b\r\nps: end\r\n",
            0,
            1,
        ),
        (0, "kill 123", "kill: ok 123\r\n", 123, 0),
        (0, "kill 456", "kill: refusing self\r\n", 0, 0),
        (1, "kill 123", "kill: error get own pid rc=77\r\n", 0, 0),
        (
            2,
            "kill 123",
            "kill: error terminate process rc=88\r\n",
            123,
            0,
        ),
        (3, "ps", "ps: error list processes rc=99\r\n", 0, 0),
        (4, "ps", "ps: error initialize pm:info rc=100\r\n", 0, 0),
        (5, "ps", "ps: 123 ?\r\nps: 456 ?\r\nps: end\r\n", 0, 1),
        (
            7,
            "ps",
            "ps: 123 ?\r\nps: 456 430000000000000b\r\nps: end\r\n",
            0,
            1,
        ),
        (
            0,
            "df",
            "df: sd total=64000000000 free=512500000 total=64.00 GB free=512.50 MB\r\ndf: end\r\n",
            0,
            0,
        ),
        (8, "df", "df: error get SD space rc=102\r\n", 0, 0),
        (0, "df extra", "df: error usage: df rc=0\r\n", 0, 0),
        (
            6,
            "ps",
            "ps: error process list exceeds capacity rc=0\r\n",
            0,
            0,
        ),
        (0, "kill", "kill: error usage: kill PID rc=0\r\n", 0, 0),
        (0, "kill nope", "kill: error invalid pid rc=0\r\n", 0, 0),
        (0, "kill -1", "kill: error invalid pid rc=0\r\n", 0, 0),
        (
            0,
            "kill 18446744073709551616",
            "kill: error invalid pid rc=0\r\n",
            0,
            0,
        ),
        (
            0,
            "kill 123 extra",
            "kill: error usage: kill PID rc=0\r\n",
            0,
            0,
        ),
        (0, "ps extra", "ps: error usage: ps rc=0\r\n", 0, 0),
    ] {
        unsafe { host_process_reset(fail) };
        protocol::test_receive(command);
        // Immediate ping must precede the queued command's output.
        protocol::test_receive("ping");
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "pong\r\n", "{command}");
        assert_eq!(unsafe { host_process_stat(0) }, 0);
        protocol::test_run_one();
        let mut actual = String::new();
        for _ in expected.lines() {
            client.read_line(&mut actual).unwrap();
        }
        assert_eq!(actual, expected, "{command}");
        assert_eq!(unsafe { host_process_stat(0) }, terminated);
        assert_eq!(unsafe { host_process_stat(1) }, exits);
    }
    unsafe { host_process_reset(0) };
    protocol::test_session(-1);
}
#[test]
fn launch_and_quit_commands() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    unsafe extern "C" {
        fn host_launched_title() -> u64;
        fn host_launch_calls() -> u32;
    }
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (fail, command, expected, terminated, exits) in [
        (
            0,
            "launch 0100123400000000",
            "launch: ok 0100123400000000",
            0,
            0,
        ),
        (
            0,
            "launch 0100ABCDEF000000",
            "launch: ok 0100abcdef000000",
            0,
            0,
        ),
        (0, "quit 0100123400000000", "quit: ok 123", 123, 1),
        (0, "quit 0000000000000000", "quit: not running", 0, 1),
        (0, "quit 430000000000000B", "quit: refusing self", 0, 1),
        (1, "quit 0100123400000000", "quit: error rc=77", 0, 1),
        (2, "quit 0100123400000000", "quit: error rc=88", 123, 1),
        (3, "quit 0100123400000000", "quit: error rc=99", 0, 0),
        (4, "quit 0100123400000000", "quit: error rc=100", 0, 0),
        (5, "quit 0100123400000000", "quit: not running", 0, 1),
        (6, "quit 0100123400000000", "quit: error rc=0", 0, 0),
        (7, "quit 0100123400000000", "quit: not running", 0, 1),
    ] {
        unsafe {
            host_process_reset(fail);
            host_launch_result(0);
        }
        protocol::test_receive(command);
        assert_eq!(unsafe { host_launch_calls() }, 0);
        protocol::test_run_one();
        let mut actual = String::new();
        client.read_line(&mut actual).unwrap();
        assert_eq!(actual, format!("{expected}\r\n"), "{command}");
        assert_eq!(unsafe { host_process_stat(0) }, terminated);
        assert_eq!(unsafe { host_process_stat(1) }, exits);
        if command.starts_with("launch") {
            assert_eq!(unsafe { host_launch_calls() }, 1);
            assert_eq!(
                unsafe { host_launched_title() },
                u64::from_str_radix(command.split_whitespace().nth(1).unwrap(), 16).unwrap()
            );
        }
    }
    // Failed AM requests must return the original result without retrying PM.
    for result in [1234, 0xAD800A08, 0xAF400A08, 0xD601] {
        unsafe { host_launch_result(result) };
        protocol::test_receive("launch 0100123400000000");
        protocol::test_run_one();
        let mut actual = String::new();
        client.read_line(&mut actual).unwrap();
        assert_eq!(actual, format!("launch: error rc={result}\r\n"));
        assert_eq!(unsafe { host_launch_calls() }, 1);
    }
    let mut attempt = false;
    log::dump(1000, |s| {
        attempt |= s == b"launch: attempt 0100123400000000"
    });
    assert!(attempt);
    for cmd in ["launch", "quit"] {
        for arg in [
            "",
            "1",
            "01001234000000000",
            "0x00123400000000",
            "g100123400000000",
            "+100123400000000",
            "0100123400000000 extra",
        ] {
            if cmd == "quit" && arg.is_empty() { continue; }
            unsafe {
                host_launch_result(0);
                host_process_reset(0);
            }
            protocol::test_receive(&format!("{cmd} {arg}"));
            protocol::test_run_one();
            let mut actual = String::new();
            client.read_line(&mut actual).unwrap();
            assert_eq!(
                actual,
                format!("{cmd}: error expected 16-hex-digit title ID rc=0\r\n")
            );
            assert_eq!(unsafe { host_launch_calls() }, 0);
            assert_eq!(unsafe { host_process_stat(0) }, 0);
            assert_eq!(unsafe { host_process_stat(1) }, 0);
        }
    }
    unsafe {
        host_launch_result(0);
        host_process_reset(0);
    }
    protocol::test_session(-1);
}

#[test]
fn streaming_http_and_truncation() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    let path = "sdmc:/switch/download";
    for chunked in [false, true] {
        for truncated in [false, true] {
            let body: Vec<u8> = (0..9999).map(|i| (i % 251) as u8).collect();
            let (url, server) = server(body.clone(), chunked, truncated);
            let mut scratch = [0; 313];
            let result = http::download(&url, path, &mut scratch, 10000);
            server.join().unwrap();
            assert_eq!(result.is_err(), truncated);
            if !truncated {
                assert_eq!(result.unwrap(), 9999);
                assert_eq!(
                    std::fs::read("build/host-sd/switch/download").unwrap(),
                    body
                );
            }
        }
    }
}
fn cnmt() -> Vec<u8> {
    let mut c = vec![0; 32 + 16 + 56 + 32];
    c[..8].copy_from_slice(&0x0100123400000000u64.to_le_bytes());
    c[12] = 0x80;
    c[14] = 16;
    c[16] = 1;
    c[48 + 32..48 + 48].fill(0x22);
    let n = 4 * 1024 * 1024 + 123;
    c[48 + 48..48 + 52].copy_from_slice(&(n as u32).to_le_bytes());
    c[48 + 54] = 1;
    c
}
fn package() -> Vec<u8> {
    let mut tik = vec![0; 0x350];
    tik[..4].copy_from_slice(&0x10004u32.to_le_bytes());
    tik[0x286] = 0x10;
    let files = vec![
        ("11111111111111111111111111111111.cnmt.nca", cnmt()),
        (
            "22222222222222222222222222222222.nca",
            vec![7; 4 * 1024 * 1024 + 123],
        ),
        ("license.tik", tik),
        ("license.cert", vec![1; 512]),
    ];
    let mut strings = Vec::new();
    let mut table = Vec::new();
    let mut data = Vec::new();
    for (name, body) in files {
        table.extend_from_slice(&(data.len() as u64).to_le_bytes());
        table.extend_from_slice(&(body.len() as u64).to_le_bytes());
        table.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        table.extend_from_slice(&[0; 4]);
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        data.extend_from_slice(&body);
    }
    let mut out = b"PFS0".to_vec();
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend(table);
    out.extend(strings);
    out.extend(data);
    out
}
#[test]
fn installer_streams_single_chunk_and_cleans_failure() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    for fail in [0, 0x1234] {
        unsafe { host_reset(fail) };
        let size = package().len() as u64;
        let (url, server) = server(package(), false, false);
        let result = install::install(&url, 5);
        assert_eq!(
            install::progress(),
            (if fail == 0 { 3 } else { 4 }, size, size)
        );
        server.join().unwrap();
        if fail == 0 {
            assert_eq!(result.unwrap(), 0x0100123400000000);
            assert_eq!(unsafe { host_stat(0) }, 4 * 1024 * 1024);
            assert_eq!(unsafe { host_stat(1) }, 2);
            assert_eq!(unsafe { host_stat(2) }, 2);
            assert_eq!(unsafe { host_stat(3) }, 1);
            assert_ne!(unsafe { host_stat(4) } & 1, 0);
        } else {
            assert_eq!(result.unwrap_err(), Error("write placeholder", fail));
            assert_eq!(unsafe { host_stat(2) }, 1);
        }
        assert!(!std::path::Path::new("build/host-sd/switch/.host-stage.nca").exists());
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.cnmt.nca").exists());
    }
}
#[test]
fn installer_continues_without_importing_invalid_or_failed_tickets() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    for (sig, warning) in [
        (
            0xb28fab5au32,
            "install: skipping invalid ticket (sig=0xb28fab5a)",
        ),
        (
            0x10006,
            "install: ticket import failed (rc=0x000003e7); continuing",
        ),
    ] {
        unsafe { host_reset(0) };
        let mut image = package();
        let count = util::le32(&image[4..]).unwrap() as usize;
        let base = 16 + 24 * count + util::le32(&image[8..]).unwrap() as usize;
        let ticket = install::entry(&image[..base], count, base as u64, 2).unwrap();
        let off = ticket.off as usize;
        image[off..off + 4].copy_from_slice(&sig.to_le_bytes());
        if sig == 0xb28fab5a {
            // A placeholder must not require a matching certificate.
            let pos = image
                .windows(12)
                .position(|s| s == b"license.cert")
                .unwrap();
            image[pos] = b'x';
        }
        let (url, server) = server(image, false, false);
        let result = install::install(&url, 5);
        server.join().unwrap();
        assert_eq!(result.unwrap(), 0x0100123400000000);
        assert_eq!(unsafe { host_stat(1) }, 2);
        assert_eq!(unsafe { host_stat(3) }, 0);
        let mut found = false;
        log::dump(1000, |line| found |= line == warning.as_bytes());
        assert!(found, "missing warning: {warning}");
    }
}

#[test]
fn malformed_cnmt_never_panics() {
    let c = cnmt();
    assert!(install::meta(&c).is_ok());
    for n in 0..c.len() {
        assert!(install::meta(&c[..n]).is_err(), "length {n}");
    }
    let mut bad = c.clone();
    bad[12] = 1;
    assert!(install::meta(&bad).is_err());
    bad = c.clone();
    bad[16..18].copy_from_slice(&1025u16.to_le_bytes());
    assert!(install::meta(&bad).is_err());
}
#[test]
fn malformed_pfs0_bounds() {
    let good = package();
    let count = 4;
    let base = 16 + 24 * count + util::le32(&good[8..]).unwrap() as usize;
    let header = &good[..base];
    assert!(install::entry(header, count, base as u64, 0).is_ok());
    for n in 0..16 + 24 * count {
        assert!(install::entry(&header[..n], count, base as u64, 0).is_err());
    }
    let mut bad = header.to_vec();
    bad[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(install::entry(&bad, count, base as u64, 0).is_err());
    bad = header.to_vec();
    bad[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(install::entry(&bad, count, base as u64, 0).is_err());
}
#[test]
fn ring_wrap_and_concurrent_reads() {
    let _guard = SERIAL.lock().unwrap();
    for _ in 0..1100 {
        log::add("ring test")
    }
    let mut n = 0;
    log::dump(1000, |_| n += 1);
    assert_eq!(n, 1000);
    let writer = std::thread::spawn(|| {
        for _ in 0..3000 {
            log::add("concurrent");
        }
    });
    for _ in 0..20 {
        log::dump(1000, |s| assert!(s == b"ring test" || s == b"concurrent"));
    }
    writer.join().unwrap();
}

#[test]
fn update_validates_image_and_restores_failed_launch() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    let root = "build/host-sd/atmosphere/contents/430000000000000B";
    std::fs::create_dir_all(root).unwrap();
    let dest = format!("{root}/exefs.nsp");
    let artifact = std::fs::read("build/swagent.nsp").unwrap();
    unsafe { host_pad_reset(); }
    let mut controller = controller::Controller::default();
    for launch in [0x5678, 0] {
        std::fs::write(&dest, b"previous image").unwrap();
        unsafe { host_launch_result(launch) };
        let (url, server) = server(artifact.clone(), false, false);
        controller.command(42, "connect".split_ascii_whitespace(), || true).unwrap();
        let result = protocol::apply_update(&url, &mut controller);
        assert_eq!(unsafe { host_pad_connected() }, 0);
        server.join().unwrap();
        if launch != 0 {
            assert_eq!(result.unwrap_err(), Error("launch replacement", launch));
            assert_eq!(std::fs::read(&dest).unwrap(), b"previous image");
        } else {
            assert_eq!(result.unwrap(), 123);
            assert_eq!(std::fs::read(&dest).unwrap(), artifact);
            assert_eq!(
                std::fs::read(format!("{root}/exefs.nsp.bak")).unwrap(),
                b"previous image"
            );
        }
        assert!(!std::path::Path::new(&format!("{root}/exefs.nsp.tmp")).exists());
    }
    let mut wrong = artifact.clone();
    let count = util::le32(&wrong[4..]).unwrap() as usize;
    let base = 16 + 24 * count + util::le32(&wrong[8..]).unwrap() as usize;
    for i in 0..count {
        let e = install::entry(&wrong[..base], count, base as u64, i).unwrap();
        if e.name == "main.npdm" {
            let npdm = e.off as usize;
            let aci = util::le32(&wrong[npdm + 0x70..]).unwrap() as usize;
            wrong[npdm + aci + 0x10] = 0xff;
            break;
        }
    }
    std::fs::write(&dest, b"untouched").unwrap();
    let (url, server) = server(wrong, false, false);
    let result = protocol::apply_update(&url, &mut controller);
    server.join().unwrap();
    assert!(result.is_err());
    assert_eq!(std::fs::read(dest).unwrap(), b"untouched");
}

#[test]
fn ping_version_status_and_busy_while_install_worker_is_blocked() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
        sync::mpsc,
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe { host_reset(0) };
    let listener = test_transport::HttpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let http = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        while !req.ends_with(b"\r\n\r\n") {
            let mut b = [0];
            socket.read_exact(&mut b).unwrap();
            req.push(b[0]);
        }
        started_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        let body = package();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        socket.write_all(&body).unwrap();
    });
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    protocol::test_receive(&format!("install http://127.0.0.1:{port}/file"));
    let worker = std::thread::spawn(protocol::test_run_one);
    started_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let mut client = BufReader::new(client);
    let mut line = String::new();
    for (command, expected) in [
        ("ping", "pong\r\n"),
        ("version", "swagent-1.37-rs sys\r\n"),
        ("status", "status: downloading rx=0 total=0\r\n"),
    ] {
        protocol::test_receive(command);
        client.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
        line.clear();
    }
    for _ in 0..9 {
        protocol::test_receive("installed")
    }
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "error: busy\r\n");
    line.clear();
    protocol::test_receive("status");
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "status: downloading rx=0 total=0\r\n");
    line.clear();
    protocol::test_receive("ping");
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "pong\r\n");
    line.clear();
    release_tx.send(()).unwrap();
    http.join().unwrap();
    worker.join().unwrap();
    client.read_line(&mut line).unwrap();
    assert!(line.starts_with("install: ok "), "{line}");
    protocol::test_session(-1);
}

#[test]
fn removed_commands_are_unknown() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for command in [
        "key A",
        "key ZR 100",
        "touch 100 200",
        "touch 0 0 100",
        "unknown",
    ] {
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, std::format!("error: unknown command: {}\r\n", command.split_ascii_whitespace().next().unwrap()), "{command}");
    }
    protocol::test_session(-1);
}

#[test]
fn installer_from_disk_stages_and_cleans_success_and_failure() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    for fail in [0, 0x1234] {
        unsafe { host_reset(fail) };
        std::fs::write("build/host-sd/switch/.install.tmp.nsp", package()).unwrap();
        let mut chunk = vec![0; 4 * 1024 * 1024];
        let result = install::install_downloaded(5, &mut chunk);
        if fail == 0 {
            assert_eq!(result.unwrap(), 0x0100123400000000);
            assert_eq!(unsafe { host_stat(1) }, 2);
            assert_eq!(unsafe { host_stat(3) }, 1);
        } else {
            assert_eq!(result.unwrap_err(), Error("write placeholder", fail));
        }
        for name in [
            ".install.tmp.nsp",
            ".install.tmp.cnmt.nca",
            ".host-stage.nca",
        ] {
            assert!(!std::path::Path::new(&format!("build/host-sd/switch/{name}")).exists());
        }
    }
}

#[test]
fn sleep_network_logic_and_checked_bounds() {
    let _guard = SERIAL.lock().unwrap();
    for rc in [4, 11, 35, 116] {
        assert!(crate::net::transient(rc));
        crate::net::failed(rc);
        assert!(!crate::net::pending());
    }
    crate::net::failed(9);
    assert!(crate::net::pending());
    let old = crate::net::epoch();
    assert_eq!(crate::net::reinit(), 0);
    assert!(!crate::net::pending());
    assert_ne!(old, crate::net::epoch());
    let mut logged = false;
    log::dump(1000, |s| logged |= s == b"net: reinit rc=0");
    assert!(logged);
    for n in 0..8 {
        let p = vec![0; n];
        assert_eq!(util::le16(&p).is_ok(), n >= 2);
        assert_eq!(util::le32(&p).is_ok(), n >= 4);
        assert!(util::le64(&p).is_err());
    }
    assert!(install::entry(&[], usize::MAX, 0, 0).is_err());
    let mut text = util::Text::<4>::new();
    text.len = usize::MAX;
    assert!(text.push(b"a").is_err());
    assert_eq!(text.bytes(), b"");
}

#[test]
fn install_network_exhaustion_preserves_download() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
        fn host_fixture_connects() -> i32;
    }
    for response in [
        c"HTTP/1.1",
        c"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial",
        c"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n64\r\npartial",
    ] {
        let _ = std::fs::remove_file("build/host-sd/switch/.install.tmp.nsp");
        unsafe {
            host_receive_fixture(response.as_ptr(), 104);
        }
        let result = install::install("http://fixture/test", 5);
        assert_eq!(unsafe { host_fixture_connects() }, 21);
        unsafe {
            host_receive_fixture(core::ptr::null(), 0);
        }
        assert_eq!(result, Err(Error("network receive", 104)));
        assert!(!std::path::Path::new("build/host-sd/switch/.swagent_sleep_guard.bin").exists());
        assert!(!crate::net::pending());
        protocol::test_session(-1);
        protocol::test_install_error(result.unwrap_err());
        let mut logged = false;
        log::dump(1000, |s| {
            logged |= s == b"install: error network receive rc=104"
        });
        assert!(logged);
        assert!(std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.cnmt.nca").exists());
    }
}

#[test]
fn bsd_reset_waits_for_calls_and_rejects_stale_descriptors() {
    use std::{
        os::unix::{io::AsRawFd, net::UnixStream},
        sync::mpsc,
        time::Duration,
    };
    let _guard = SERIAL.lock().unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let call = std::thread::spawn(move || {
        crate::net::GATE.with(|_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // A blocked download must not serialize a ping/send behind it.
    crate::net::GATE.with(|_| ());
    let (mut server, _client) = UnixStream::pair().unwrap();
    let stale = io::Socket::new(server.as_raw_fd());
    let (done_tx, done_rx) = mpsc::channel();
    let reset = std::thread::spawn(move || {
        done_tx.send(crate::net::reinit()).unwrap();
    });
    assert!(done_rx.recv_timeout(Duration::from_millis(30)).is_err());
    release_tx.send(()).unwrap();
    call.join().unwrap();
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
    reset.join().unwrap();
    assert_eq!(stale.read(&mut [0]), Err(Error("network reset", 0)));
    drop(stale);
    server.write_all(b"still open").unwrap();
}

#[test]
fn remote_connect_failure_does_not_reset_listener_and_init_failure_retries() {
    let _guard = SERIAL.lock().unwrap();
    unsafe extern "C" {
        fn host_connect_failure(error: i32);
        fn host_reinit_failures(n: u32);
    }
    for code in [11, 9] {
        unsafe {
            host_connect_failure(code);
        }
        let result = io::Socket::connect(c"fixture".as_ptr(), c"80".as_ptr());
        unsafe {
            host_connect_failure(0);
        }
        assert!(matches!(result, Err(Error("HTTP connect", e)) if e == code as u32));
        assert!(!crate::net::pending());
    }
    unsafe {
        host_reinit_failures(1);
    }
    crate::net::recover();
    assert!(crate::net::ready());
    assert!(!crate::net::pending());
    let mut failed = false;
    let mut recovered = false;
    log::dump(1000, |s| {
        failed |= s == b"net: reinit rc=123";
        recovered |= s == b"net: reinit rc=0";
    });
    assert!(failed && recovered);
}

#[test]
fn status_formatting() {
    for (phase, name) in [
        (0, "idle"),
        (1, "downloading"),
        (2, "writing"),
        (3, "done"),
        (4, "error"),
    ] {
        assert_eq!(
            protocol::format_status(phase, 0, 0).str(),
            format!("status: {name} rx=0 total=0")
        );
    }
    assert_eq!(
        protocol::format_status(1, 1, 3).str(),
        "status: downloading rx=1 total=3 pct=33.3"
    );
    assert_eq!(
        protocol::format_status(3, 42, 42).str(),
        "status: done rx=42 total=42 pct=100.0"
    );
    assert!(protocol::format_status(2, u64::MAX, u64::MAX)
        .str()
        .ends_with("pct=100.0"));
    assert!(protocol::format_status(4, u64::MAX, 1)
        .str()
        .ends_with("pct=1844674407370955161500.0"));
}

#[test]
fn install_http_range_resume_restart_and_complete() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    let path = "sdmc:/switch/range";
    for code in [206, 200] {
        let listener = test_transport::HttpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/range",
            listener.local_addr().unwrap().port()
        );
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut b = [0];
                    socket.read_exact(&mut b).unwrap();
                    request.push(b[0]);
                }
                let request = String::from_utf8(request).unwrap();
                if attempt == 0 {
                    assert!(!request.contains("Range:"));
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
                        .unwrap();
                } else {
                    assert!(request.contains("Range: bytes=3-\r\n"));
                    let response = match code {
                        206 => "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndef",
                        200 => "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nuvwxyz",
                        _ => "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nContent-Range: bytes */3\r\n\r\n",
                    };
                    socket.write_all(response.as_bytes()).unwrap();
                }
            }
        });
        let mut scratch = [0; 16];
        let size = http::download_install(&url, path, &mut scratch, 100).unwrap();
        server.join().unwrap();
        let expected: &[u8] = match code {
            206 => b"abcdef",
            200 => b"uvwxyz",
            _ => b"abc",
        };
        assert_eq!(
            std::fs::read("build/host-sd/switch/range").unwrap(),
            expected
        );
        assert_eq!(size, expected.len() as u64);
        assert_eq!(install::progress().1, size);
        assert_eq!(install::progress().2, size);
    }
}

#[test]
fn install_range_fixtures_across_commands() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
        fn host_fixture_request() -> *const core::ffi::c_char;
    }
    let path = "sdmc:/switch/range-fixture";
    let url = "http://fixture/range-fixture";
    let mut scratch = [0; 16];
    for code in [206, 200, 416, 404] {
        // A different URL must discard old bytes, even before the GET succeeds.
        std::fs::write("build/host-sd/switch/range-fixture", b"stale").unwrap();
        unsafe {
            host_receive_fixture(
                c"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".as_ptr(),
                104,
            );
        }
        assert!(http::download_install(&format!("{url}/{code}"), path, &mut scratch, 100).is_err());
        assert_eq!(
            std::fs::read("build/host-sd/switch/range-fixture").unwrap(),
            b"abc"
        );
        let response = match code {
            206 => c"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndef",
            200 => c"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nuvwxyz",
            416 => c"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nContent-Range: bytes */3\r\n\r\n",
            _ => c"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        };
        unsafe {
            host_receive_fixture(response.as_ptr(), 104);
        }
        let result = http::download_install(&format!("{url}/{code}"), path, &mut scratch, 100);
        let request = unsafe { std::ffi::CStr::from_ptr(host_fixture_request()) }
            .to_str()
            .unwrap();
        assert!(request.contains("Range: bytes=3-\r\n"));
        unsafe {
            host_receive_fixture(core::ptr::null(), 0);
        }
        if code == 404 || code == 416 {
            assert_eq!(result, Err(Error("HTTP status", code)));
            continue;
        }
        let expected: &[u8] = match code {
            206 => b"abcdef",
            200 => b"uvwxyz",
            _ => b"abc",
        };
        assert_eq!(result.unwrap(), expected.len() as u64);
        assert_eq!(
            std::fs::read("build/host-sd/switch/range-fixture").unwrap(),
            expected
        );
        assert_eq!(install::progress().1, expected.len() as u64);
        assert_eq!(install::progress().2, expected.len() as u64);
    }
}

#[test]
fn invalid_download_is_removed_before_resume() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    std::fs::write("build/host-sd/switch/.install.tmp.nsp", b"invalid package").unwrap();
    let mut chunk = [0; 32];
    assert!(install::install_downloaded(5, &mut chunk).is_err());
    assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
}

#[test]
fn system_settings_commands_and_readback() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    unsafe extern "C" {
        fn host_settings_fail(fail: u32);
    }
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (fail, command, expected) in [
        (0, "sleep off", "sleep: ok off"),
        (0, "set sleep", "set: sleep off handheld=5 console=5"),
        (0, "sleep off", "sleep: ok off"),
        (0, "sleep on", "sleep: ok on"),
        (0, "set sleep", "set: sleep on handheld=2 console=3"),
        (0, "sleep", "sleep: error usage: sleep <on|off> rc=0"),
        (0, "sleep ON", "sleep: error usage: sleep <on|off> rc=0"),
        (
            0,
            "sleep off extra",
            "sleep: error usage: sleep <on|off> rc=0",
        ),
        (0, "set", "set: error usage: set KEY rc=0"),
        (0, "set battery 10", "set: error usage: set KEY rc=0"),
        (0, "set arbitrary", "set: error unknown setting key rc=0"),
        (0, "set firmware", "set: firmware 23.0.0"),
        (0, "set hostname", "set: hostname Switch  name"),
        (0, "set serial", "set: serial XAW000000"),
        (0, "set battery", "set: battery 87%"),
        (0, "set temperature", "set: temperature 42 C"),
        (1, "sleep off", "sleep: error initialize set:sys rc=91"),
        (2, "sleep off", "sleep: error read sleep settings rc=92"),
        (3, "sleep off", "sleep: error write sleep settings rc=93"),
        (4, "sleep on", "sleep: ok mixed"),
        (0, "sleep on", "sleep: ok on"),
    ] {
        unsafe {
            host_settings_fail(fail);
        }
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, format!("{expected}\r\n"), "{command}");
    }
    unsafe {
        host_settings_fail(0);
    }
    protocol::test_session(-1);
    for (handheld, console, expected) in [
        (5, 5, "off"),
        (0, 4, "on"),
        (5, 0, "mixed"),
        (3, 5, "mixed"),
    ] {
        assert_eq!(
            protocol::format_sleep(&ffi::SleepSettings {
                flags: 99,
                handheld,
                console
            }),
            expected
        );
    }
}

#[test]
fn sleep_guard_save_restore_and_crash_recovery() {
    unsafe extern "C" {
        fn host_settings_fail(fail: u32);
    }
    let _serial = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_settings_fail(0);
    }
    let path = "build/host-sd/switch/.swagent_sleep_guard.bin";
    sleep_guard::cancel();
    let original = ffi::SleepSettings {
        flags: 0xa5,
        handheld: 2,
        console: 3,
    };
    let read = || {
        let mut s = ffi::SleepSettings::default();
        assert_eq!(unsafe { ffi::setsysGetSleepSettings(&mut s) }, 0);
        (s.flags, s.handheld, s.console)
    };
    assert_eq!(unsafe { ffi::setsysSetSleepSettings(&original) }, 0);
    sleep_guard::begin().unwrap();
    assert_eq!(read(), (0xa5, 5, 5));
    let record = std::fs::read(path).unwrap();
    assert_eq!(&record[..8], b"SWASLP01");
    sleep_guard::restore();
    assert_eq!(read(), (0xa5, 2, 3));
    assert!(!std::path::Path::new(path).exists());
    sleep_guard::begin().unwrap();
    sleep_guard::recover(); // Simulates a fresh module: all state comes from SD.
    assert_eq!(read(), (0xa5, 2, 3));
    assert!(!std::path::Path::new(path).exists());
    sleep_guard::begin().unwrap();
    assert_eq!(unsafe { ffi::setsysSetSleepSettings(&original) }, 0);
    sleep_guard::recover(); // User changed settings after the crash.
    assert_eq!(read(), (0xa5, 2, 3));
    assert!(!std::path::Path::new(path).exists());
    sleep_guard::begin().unwrap();
    sleep_guard::cancel(); // Successful manual sleep off cancels restoration.
    sleep_guard::restore();
    assert_eq!(read(), (0xa5, 5, 5));
    assert_eq!(unsafe { ffi::setsysSetSleepSettings(&original) }, 0);
    for bad in [b"bad".as_slice(), &[0; 20]] {
        std::fs::write(path, bad).unwrap();
        sleep_guard::recover();
        assert_eq!(read(), (0xa5, 2, 3));
        assert!(!std::path::Path::new(path).exists());
    }
    sleep_guard::begin().unwrap();
    unsafe {
        host_settings_fail(3);
    }
    sleep_guard::restore();
    assert!(std::path::Path::new(path).exists());
    unsafe {
        host_settings_fail(0);
    }
    sleep_guard::recover();
    assert_eq!(read(), (0xa5, 2, 3));
    assert!(!std::path::Path::new(path).exists());
    unsafe {
        host_settings_fail(2);
    }
    assert!(sleep_guard::begin().is_err());
    assert!(!std::path::Path::new(path).exists());
    unsafe {
        host_settings_fail(0);
    }
}

#[test]
fn max17050_decode_fixtures() {
    // Derived vectors from hekate bdk/power/max17050.c constants:
    // (raw >> 3)*625/1000 mV; signed raw * 156.25 uA.
    for (raw, expected) in [(0u16, 0), (7, 0), (8, 0), (16, 1),
                            (0xb900, 3700), (0xc800, 4000), (0xffff, 5119)] {
        assert_eq!(crate::power::voltage_mv(raw.to_le_bytes()), expected);
    }
    for (raw, expected) in [(0u16, 0.0), (1, 0.15625), (0xffff, -0.15625),
                            (0x1900, 1000.0), (0xe700, -1000.0),
                            (0x8000, -5120.0), (0x7fff, 5119.84375)] {
        assert_eq!(crate::power::current_ma(raw.to_le_bytes()), expected);
    }
}

#[test]
fn power_queued_command_and_fallback() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::AsRawFd, net::UnixStream}};
    unsafe extern "C" { fn host_power_fixture(fail: u32, charger: u32); }
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (fail, charger, command, expected) in [
        (0, 0, "power", "power: vbus? no — battery 3700mV -1000.00mA -3.70W soc=87% charger=none"),
        (0, 1, "power", "power: vbus? no — battery 3700mV -1000.00mA -3.70W soc=87% charger=official"),
        (0, 2, "power", "power: vbus? no — battery 3700mV -1000.00mA -3.70W soc=87% charger=usb"),
        (1, 3, "power", "power: soc=87% charger=usb (battery telemetry unavailable: i2c rc=91)"),
        (2, 0, "power", "power: error read psm rc=92"),
        (0, 0, "power extra", "power: error usage: power rc=0"),
    ] {
        unsafe { host_power_fixture(fail, charger); }
        protocol::test_receive(command);
        // ping passes the queued power command before the worker runs.
        protocol::test_receive("ping");
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "pong\r\n");
        protocol::test_run_one();
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, format!("{expected}\r\n"));
    }
    protocol::test_session(-1);
}

#[test]
fn md5_known_vectors_and_fragmentation() {
    for (data, expected) in [
        (Vec::new(), "d41d8cd98f00b204e9800998ecf8427e"),
        (b"abc".to_vec(), "900150983cd24fb0d6963f7d28e17f72"),
        (
            (0..1024 * 1024).map(|i| (i % 256) as u8).collect(),
            "c35cc7d8d91728a0cb052831bc4ef372",
        ),
    ] {
        for block in [1, 63, 64, 65, 4096, 4 * 1024 * 1024] {
            let mut h = md5::Md5::new();
            for part in data.chunks(block) {
                h.update(part);
            }
            assert_eq!(h.finish().str(), expected);
        }
    }
    assert_eq!(
        md5::expected("md5=900150983CD24FB0D6963F7D28E17F72")
            .unwrap()
            .str(),
        "900150983cd24fb0d6963f7d28e17f72"
    );
    for arg in [
        "md5=abc",
        "sha256=abcd",
        "md5=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
    ] {
        assert!(md5::expected(arg).is_err());
    }
}

// Deterministic mock HTTP transport also works where localhost binding is denied.
#[test]
fn download_hash_gate_and_restart_truncation() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            unsafe {
                host_receive_fixture(core::ptr::null(), 0);
            }
        }
    }
    let _reset = Reset;
    for expected in [
        "900150983cd24fb0d6963f7d28e17f72",
        "00000000000000000000000000000000",
    ] {
        unsafe {
            host_reset(0);
            host_receive_fixture(
                c"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".as_ptr(),
                104,
            );
        }
        let mut lines = Vec::new();
        let result = install::install_checked(
            &format!("http://fixture/hash/{expected}"),
            5,
            Some(expected),
            &mut |line| lines.push(line.to_owned()),
        );
        if expected.starts_with("900") {
            assert_eq!(lines, ["install: hash ok"]);
            // Hash passes, then the intentionally non-PFS0 body is rejected.
            assert_eq!(result, Err(Error("short file read", 0)));
        } else {
            assert_eq!(result, Err(Error("hash mismatch", 0)));
            assert_eq!(lines,[format!("install: error hash mismatch (got 900150983cd24fb0d6963f7d28e17f72 expected {expected}) rc=0")]);
        }
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
        assert_eq!(unsafe { host_stat(1) }, 0); // No NCM registration.
    }
    let path = "sdmc:/switch/restart-proof";
    let url = "http://fixture/restart-proof";
    let mut chunk = [0; 16];
    unsafe {
        host_receive_fixture(
            c"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcde".as_ptr(),
            104,
        );
    }
    assert!(http::download_install(url, path, &mut chunk, 100).is_err());
    assert_eq!(
        std::fs::metadata("build/host-sd/switch/restart-proof")
            .unwrap()
            .len(),
        5
    );
    unsafe {
        host_receive_fixture(c"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 5-6/7\r\n\r\nfg".as_ptr(),104);
    }
    assert_eq!(
        http::download_install(url, path, &mut chunk, 100),
        Err(Error("Content-Range total mismatch", 0))
    );
    assert_eq!(
        std::fs::read("build/host-sd/switch/restart-proof").unwrap(),
        b"abcde"
    );
    unsafe {
        host_receive_fixture(c"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n".as_ptr(), 104);
    }
    assert!(http::download_install(url, path, &mut chunk, 100).is_err());
    assert_eq!(install::progress().1, 0);
    assert_eq!(
        std::fs::metadata("build/host-sd/switch/restart-proof")
            .unwrap()
            .len(),
        0
    );
    unsafe {
        host_receive_fixture(
            c"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nxy".as_ptr(),
            104,
        );
    }
    assert_eq!(
        http::download_install(url, path, &mut chunk, 100).unwrap(),
        2
    );
    assert_eq!(
        std::fs::read("build/host-sd/switch/restart-proof").unwrap(),
        b"xy"
    );
    assert_eq!(install::progress().1, 2);
}

#[test]
fn install_hash_mock_http_server() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    let body = package();
    let mut h = md5::Md5::new();
    h.update(&body);
    let digest = h.finish();
    for expected in [digest.str(), "00000000000000000000000000000000"] {
        unsafe {
            host_reset(0);
        }
        let (url, server) = server(body.clone(), false, false);
        let mut lines = Vec::new();
        let result =
            install::install_checked(&url, 5, Some(expected), &mut |s| lines.push(s.to_owned()));
        server.join().unwrap();
        if expected == digest.str() {
            assert!(result.is_ok());
            assert_eq!(lines, ["install: hash ok"]);
            assert_eq!(unsafe { host_stat(1) }, 2);
        } else {
            assert_eq!(result, Err(Error("hash mismatch", 0)));
            assert_eq!(unsafe { host_stat(1) }, 0);
        }
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
    }
}

#[test]
fn hash_query_streams_and_enforces_read_rules() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    let body: Vec<u8> = (0..4 * 1024 * 1024 + 71).map(|i| (i % 251) as u8).collect();
    std::fs::write("build/host-sd/switch/hash-query", &body).unwrap();
    let mut h = md5::Md5::new();
    h.update(&body);
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut reader = BufReader::new(client);
    for (command, expected) in [
        (
            "hash sdmc:/switch/hash-query",
            format!("hash: md5 {}\r\n", h.finish().str()),
        ),
        (
            "hash ../switch/hash-query",
            "hash: error path not allowed rc=0\r\n".to_owned(),
        ),
    ] {
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
    }
    let f = std::fs::File::create("build/host-sd/switch/hash-query").unwrap();
    f.set_len(8 * 1024 * 1024 * 1024 + 1).unwrap();
    drop(f);
    protocol::test_receive("hash switch/hash-query");
    protocol::test_run_one();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "hash: error too large rc=0\r\n");
    std::fs::remove_file("build/host-sd/switch/hash-query").unwrap();
}

#[test]
fn install_hash_includes_resumed_prefix() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
    }
    let mut chunk = [0; 16];
    for (suffix,expected_line) in [
        (c"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndef", "install: hash ok"),
        (c"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndeg", "install: error hash mismatch"),
    ] {
        let url=format!("http://fixture/hash-resume/{expected_line}").replace(' ',"-");
        unsafe { host_reset(0); host_receive_fixture(c"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".as_ptr(),104); }
        assert!(http::download_install(&url,"sdmc:/switch/.install.tmp.nsp",&mut chunk,100).is_err());
        unsafe { host_receive_fixture(suffix.as_ptr(),104); }
        let mut lines=Vec::new();
        let result=install::install_checked(&url,5,Some("e80b5017098950fc58aad83c8c14978e"),&mut |line| lines.push(line.to_owned()));
        unsafe { host_receive_fixture(core::ptr::null(),0); }
        assert!(result.is_err());
        assert!(lines[0].starts_with(expected_line));
        assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
        assert_eq!(unsafe { host_stat(1) },0);
    }
}

#[test]
fn wifi_switchbrew_wire_fixture() {
    let p = crate::wifi::profile(b"test", b"password").unwrap();
    let mut expected = [0u8; 0x17c];
    expected[0] = 1;
    expected[13] = 1;
    expected[192..194].copy_from_slice(&[0xdc, 0x05]);
    expected[210..214].copy_from_slice(b"test");
    expected[274..278].copy_from_slice(&[1, 1, 1, 0]);
    expected[278..283].copy_from_slice(b"\x04test");
    expected[311..314].copy_from_slice(&[0, 6, 4]);
    expected[314..323].copy_from_slice(b"\x08password");
    assert_eq!(p, expected); // Includes UUID, proxy, address, tail padding zeros.
}
#[test]
fn wifi_length_prefix_boundaries() {
    let p = crate::wifi::profile(&[b's'; 32], &[b'k'; 63]).unwrap();
    assert_eq!(p[0x116], 32);
    assert_eq!(&p[0x117..0x137], &[b's'; 32]);
    assert_eq!(p[0x137], 0); // NonBroadcast, not an SSID terminator.
    assert_eq!(p[0x13a], 63);
    assert_eq!(&p[0x13b..0x17a], &[b'k'; 63]);
    assert_eq!(&p[0x17a..], &[0, 0]);
    for (ssid, key) in [(b"".as_slice(), b"password".as_slice()),
        (&[b's'; 33], b"password"), (b"ssid", b"short"), (b"ssid", &[b'k'; 64])] {
        assert!(crate::wifi::profile(ssid, key).is_err());
    }
}

#[test]
fn wifi_ipc_error_keeps_worker_responsive() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::AsRawFd, net::UnixStream}};
    let _guard = SERIAL.lock().unwrap();
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (command, expected) in [
        ("wifi", "wifi: error rc=123\r\n"),
        (" wifi join \"my ssid\" \"my password\"", "wifi: join error rc=123\r\n"),
    ] {
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
        protocol::test_receive("ping");
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "pong\r\n");
    }
    protocol::test_session(-1);
}

#[test]
fn refused_install_reports_errno_without_retry_or_listener_reset() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::AsRawFd, net::UnixStream}, time::{Duration, Instant}};
    unsafe extern "C" { fn host_connect_failure(error: i32); }
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    unsafe { host_connect_failure(111); }
    let started = Instant::now();
    protocol::test_receive("install http://fixture/refused sd");
    protocol::test_run_one();
    unsafe { host_connect_failure(0); }
    let mut line = String::new();
    BufReader::new(client).read_line(&mut line).unwrap();
    assert_eq!(line, "install: error HTTP connect rc=111\r\n");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!crate::net::pending());
    protocol::test_session(-1);
}

#[test]
fn accept_responds_during_upload_and_recovers_after_listener_failure() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::IntoRawFd, net::UnixStream}, time::{Duration, Instant}};
    unsafe extern "C" {
        fn host_listener_fixture(enabled: i32, client: i32, error: i32);
        fn host_listen_failure(error: i32);
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (upload_server, mut upload_client) = UnixStream::pair().unwrap();
    unsafe { host_listener_fixture(1, upload_server.into_raw_fd(), 0); }
    let mut listener = -1;
    protocol::test_serve_step(&mut listener);
    assert!(listener >= 0);
    let upload_lane = std::thread::spawn(|| protocol::test_client_once(0));
    upload_client.write_all(b"put switch/concurrent-upload 1024\r\na").unwrap();
    // Another connection is admitted while the first lane waits for its body.
    let (ping_server, mut ping_client) = UnixStream::pair().unwrap();
    ping_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    unsafe { host_listener_fixture(1, ping_server.into_raw_fd(), 0); }
    let started = Instant::now();
    assert!(protocol::test_listener_step(listener));
    let ping_lane = std::thread::spawn(|| protocol::test_client_once(1));
    ping_client.write_all(b"ping\r\n").unwrap();
    let mut line = String::new();
    let mut reader = BufReader::new(ping_client);
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "pong\r\n");
    assert!(started.elapsed() < Duration::from_secs(2));
    // An accept failure closes this listener; a recreated listener serves again.
    unsafe { host_listener_fixture(1, -1, 9); }
    protocol::test_serve_step(&mut listener);
    assert_eq!(listener, -1);
    unsafe { host_listen_failure(24); }
    protocol::test_serve_step(&mut listener);
    assert_eq!(listener, -24);
    unsafe { host_listen_failure(0); }
    let (new_server, mut new_client) = UnixStream::pair().unwrap();
    new_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    unsafe { host_listener_fixture(1, new_server.into_raw_fd(), 0); }
    protocol::test_serve_step(&mut listener);
    assert!(listener >= 0);
    let replacement_lane = std::thread::spawn(|| protocol::test_client_once(2));
    new_client.write_all(b"ping\r\n").unwrap();
    let mut new_reader = BufReader::new(new_client);
    line.clear();
    new_reader.read_line(&mut line).unwrap();
    assert_eq!(line, "pong\r\n");
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(upload_client); drop(reader); drop(new_reader);
    upload_lane.join().unwrap(); ping_lane.join().unwrap(); replacement_lane.join().unwrap();
    assert!(!std::path::Path::new("build/host-sd/switch/concurrent-upload").exists());
    unsafe { ffi::sa_listener_close(listener); host_listener_fixture(0, -1, 0); }
}

#[test]
fn hung_install_operation_times_out_without_reusing_its_lane() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::AsRawFd, net::UnixStream}, time::{Duration, Instant}};
    unsafe extern "C" {
        fn host_connect_block(block: i32);
        fn host_connect_entered() -> i32;
        fn host_clock_offset(ms: u64);
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    unsafe { host_connect_block(1); }
    protocol::test_receive("install http://fixture/stuck sd");
    let worker = std::thread::spawn(protocol::test_run_one);
    let start = Instant::now();
    while unsafe { host_connect_entered() } == 0 {
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    // The dedicated heartbeat accept/reply path runs while the real worker is stuck.
    {
        use std::os::unix::io::IntoRawFd;
        let (hb_server, mut hb_client)=UnixStream::pair().unwrap();
        hb_client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let heartbeat=std::thread::spawn(move || {
            unsafe extern "C" { fn host_listener_fixture(enabled:i32,client:i32,error:i32); fn host_heartbeat_run(); }
            unsafe { host_listener_fixture(1,hb_server.into_raw_fd(),0); host_heartbeat_run(); }
            heartbeat::serve(core::ptr::null_mut());
            unsafe { host_listener_fixture(0,-1,0); }
        });
        hb_client.write_all(b"x").unwrap();
        let mut pong=[0u8;5]; hb_client.read_exact(&mut pong).unwrap();
        assert_eq!(&pong,b"pong\n");
        let mut eof=[0]; assert_eq!(hb_client.read(&mut eof).unwrap(),0);
        heartbeat.join().unwrap();
        assert!(!worker.is_finished());
    }
    // Simulate a native call that ignores socket timeouts. The listener's
    // watchdog must reply even though the command thread cannot return yet.
    unsafe { host_clock_offset(30_001); }
    protocol::check_budget();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "install: error wall-clock budget rc=110\r\n");
    assert!(!worker.is_finished());
    protocol::test_receive("ping");
    line.clear(); reader.read_line(&mut line).unwrap();
    assert_eq!(line, "pong\r\n");
    protocol::test_receive("log 5");
    let mut saw_file=false;
    loop {
        line.clear(); reader.read_line(&mut line).unwrap();
        if line=="previous boot evidence\r\n" { saw_file=true; }
        if line=="log: end\r\n" { break; }
    }
    assert!(saw_file);
    assert!(!worker.is_finished());
    unsafe { host_connect_block(0); }
    worker.join().unwrap();
    unsafe { host_clock_offset(0); }
    protocol::test_receive("ping");
    line.clear(); reader.read_line(&mut line).unwrap();
    assert_eq!(line, "pong\r\n"); // No duplicate install error after late return.
    protocol::test_session(-1);
}

// Unix socket pairs exercise the HTTP stream and blocked-worker paths even in
// sandboxes which prohibit binding TCP loopback ports. Production uses TCP.
mod test_transport {
    use std::{net::{SocketAddr, Ipv4Addr}, os::unix::{net::UnixStream, io::IntoRawFd},
        sync::{Mutex, mpsc, atomic::{AtomicU16, Ordering}}};
    static NEXT_PORT: AtomicU16 = AtomicU16::new(18000);
    static LISTENERS: Mutex<Vec<(u16, mpsc::Sender<UnixStream>)>> = Mutex::new(Vec::new());
    pub struct HttpListener { port: u16, incoming: mpsc::Receiver<UnixStream> }
    impl HttpListener {
        pub fn bind(_: &str) -> std::io::Result<Self> {
            let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
            let (tx, incoming) = mpsc::channel();
            LISTENERS.lock().unwrap().push((port, tx));
            Ok(Self {port, incoming})
        }
        pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
            Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)))
        }
        pub fn accept(&self) -> std::io::Result<(UnixStream, SocketAddr)> {
            let stream = self.incoming.recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
            Ok((stream, self.local_addr()?))
        }
    }
    impl Drop for HttpListener {
        fn drop(&mut self) { LISTENERS.lock().unwrap().retain(|(p,_)| *p != self.port); }
    }
    #[no_mangle]
    pub extern "C" fn host_test_connect(port: u16) -> i32 {
        let listeners = LISTENERS.lock().unwrap();
        let Some((_, tx)) = listeners.iter().find(|(p,_)| *p == port) else { return -1; };
        let Ok((client, server)) = UnixStream::pair() else { return -1; };
        if tx.send(server).is_err() { return -1; }
        client.into_raw_fd()
    }
}

#[test]
fn nro_version_and_bare_quit() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::IntoRawFd, net::UnixStream}};
    extern "C" { fn host_edition(nro: i32); fn host_did_quit() -> i32; }
    let _guard = SERIAL.lock().unwrap();
    for nro in [0, 1] {
        setup();
        let (server, client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        protocol::test_session(server.into_raw_fd());
        unsafe { host_edition(nro); }
        let mut client = BufReader::new(client);
        protocol::test_receive("version");
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, format!("swagent-1.37-rs {}\r\n", if nro==1 { "nro" } else { "sys" }));
        protocol::test_receive("quit   ");
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "quit: ok\r\n");
        line.clear();
        assert_eq!(client.read_line(&mut line).unwrap(), 0);
        assert_eq!(unsafe { host_did_quit() }, 0);
        protocol::test_session(-1);
    }
    unsafe { host_edition(0); }
}

#[test]
fn boot_log_format_and_installed_confirmation() {
    assert_eq!(log::boot_line(12345).str(),"boot uptime_ms=12345 version=swagent-1.37-rs");
    assert_eq!(installed::parse("installed").unwrap(),None);
    assert_eq!(installed::parse("installed del 430000000000000B del-430000000000000B-confirm").unwrap(),Some(0x430000000000000b));
    for line in ["installed del 430000000000000B", "installed del 430000000000000B confirm", "installed del 430000000000000B del-430000000000000b-confirm", "installed del xyz del-xyz-confirm", "installed extra", "installed del 430000000000000B del-430000000000000B-confirm extra"] {
        assert!(installed::parse(line).is_err(),"{line}");
    }
    let mut lines=Vec::new();
    installed::run("installed",&mut |p| {lines.push(p.to_vec()); Ok(())}).unwrap();
    assert_eq!(lines[0],b"430000000000000B stale swagent");
}

#[test]
fn accepted_commands_wake_persistent_worker_within_one_second() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::{AsRawFd, IntoRawFd}, net::{UnixListener, UnixStream}}, time::{Duration, Instant}};
    let _guard = SERIAL.lock().unwrap();
    setup();
    protocol::test_session(-1);
    protocol::test_worker_start();
    let worker = std::thread::spawn(|| protocol::worker(core::ptr::null_mut()));
    let path = std::env::temp_dir().join(std::format!("swagent-dispatch-{}.sock", std::process::id()));
    unsafe extern "C" { fn host_listener_fixture(enabled: i32, client: i32, error: i32); }
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => Some(listener),
        // Managed hosts may prohibit bind even for filesystem Unix sockets.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
        Err(e) => panic!("bind dispatch test socket: {e}"),
    };
    let mut client = if let Some(listener) = &listener {
        let client = UnixStream::connect(&path).unwrap();
        assert!(protocol::test_listener_step(listener.as_raw_fd()));
        client
    } else {
        std::eprintln!("bind prohibited: using real socketpair with accept fixture");
        let (server, client) = UnixStream::pair().unwrap();
        unsafe { host_listener_fixture(1, server.into_raw_fd(), 0); }
        assert!(protocol::test_listener_step(-1));
        client
    };
    client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let lane = std::thread::spawn(|| protocol::test_client_once(0));
    let mut reader = BufReader::new(client.try_clone().unwrap());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut before = Vec::new();
        log::dump(1000, |line| before.push(String::from_utf8_lossy(line).into_owned()));
        // Separate arrivals exercise the worker both asleep and already running.
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(20));
            let start = Instant::now();
            client.write_all(b"ps\r\n").unwrap();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                assert!(line.starts_with("ps: "), "{line}");
                if line == "ps: end\r\n" { break; }
            }
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        client.write_all(b"zzz\r\n").unwrap();
        let mut unknown = String::new();
        assert!(reader.read_line(&mut unknown).unwrap() > 0);
        assert_eq!(unknown, "error: unknown command: zzz\r\n");
        let mut lines = Vec::new();
        log::dump(1000, |line| lines.push(String::from_utf8_lossy(line).into_owned()));
        for (cmd, expected) in [("ps", 8), ("zzz", 1)] {
            let count = |logs: &[String]| logs.iter().filter(|s| s.starts_with("enqueue:") && s.ends_with(&std::format!("cmd={cmd}"))).count();
            assert_eq!(count(&lines) - count(&before), expected, "enqueue count for {cmd}");
            assert!(lines.iter().any(|s| s.starts_with("pickup:") && s.ends_with(&std::format!("cmd={cmd}"))));
        }
        assert!(lines.iter().any(|s| s.starts_with("pickup:") && s.contains("queue_ms=") && s.ends_with("cmd=ps")));
    }));
    client.shutdown(std::net::Shutdown::Both).unwrap();
    drop(reader);
    lane.join().unwrap();
    protocol::test_worker_stop();
    worker.join().unwrap();
    if listener.is_some() { std::fs::remove_file(path).unwrap(); }
    drop(listener);
    unsafe { host_listener_fixture(0, -1, 0); }
    if let Err(e) = result { std::panic::resume_unwind(e); }
}

#[test]
fn download_progress_renews_budget_and_stall_expires() {
    unsafe extern "C" {
        fn host_receive_bytes(p: *const u8, n: usize, error: i32);
        fn host_receive_step(ms: u64);
        fn host_clock_offset(ms: u64);
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    let size = 4 * 1024 * 1024;
    let mut response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", size * 20).into_bytes();
    response.resize(response.len() + size * 20, 0x5a);
    let mut chunk = util::Buffer::new(size).unwrap();
    unsafe {
        host_receive_bytes(response.as_ptr(), response.len(), 0);
        host_receive_step(20_000);
    }
    budget::begin();
    assert_eq!(http::download("http://fixture/progress", "sdmc:/switch/progress", &mut chunk, (size * 20) as u64), Ok((size * 20) as u64));
    assert!(!budget::expired()); // 400 seconds exceeds ten grace windows.
    budget::end();
    unsafe { host_clock_offset(0); host_receive_step(30_001); }
    budget::begin();
    assert_eq!(http::download("http://fixture/stall", "sdmc:/switch/progress", &mut chunk, (size * 20) as u64), Err(Error("operation wall-clock budget", 110)));
    assert!(budget::expired());
    budget::end();
    unsafe { host_receive_step(0); host_clock_offset(0); host_receive_bytes(core::ptr::null(), 0, 0); }
}

#[test]
fn put_one_megabyte_wire_roundtrip() {
    unsafe extern "C" { fn host_listener_fixture(enable: i32, fd: i32, error: i32); }
    use std::{io::{BufRead, BufReader}, os::unix::{io::IntoRawFd, net::UnixStream}};
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, mut client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    unsafe { host_listener_fixture(1, server.into_raw_fd(), 0); }
    let mut listener = -1;
    protocol::test_serve_step(&mut listener);
    let worker = std::thread::spawn(|| protocol::test_client_once(0));
    let body: Vec<u8> = (0..1024*1024).map(|i| (i % 251) as u8).collect();
    client.write_all(b"put switch/one-megabyte 1048576\r\n").unwrap();
    client.write_all(&body).unwrap();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "put: ok 1048576\r\n");
    assert_eq!(std::fs::read("build/host-sd/switch/one-megabyte").unwrap(), body);
    drop(reader);
    worker.join().unwrap();
    unsafe { ffi::sa_listener_close(listener); host_listener_fixture(0, -1, 0); }
}

#[test]
fn receive_transient_storm_mid_body_succeeds() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
        fn host_receive_storm(at: usize, count: i32);
        fn host_fixture_connects() -> i32;
    }
    let header = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n";
    let response = std::ffi::CString::new(format!("{header}abcdef")).unwrap();
    unsafe {
        host_receive_fixture(response.as_ptr(), 104);
        host_receive_storm(header.len()+3, 100);
    }
    let mut chunk = [0;3];
    let result = http::download_install("http://fixture/storm", "sdmc:/switch/storm", &mut chunk, 100);
    let connects = unsafe { host_fixture_connects() };
    unsafe { host_receive_fixture(core::ptr::null(), 0); }
    assert_eq!(result, Ok(6));
    assert_eq!(connects, 1);
    assert_eq!(std::fs::read("build/host-sd/switch/storm").unwrap(), b"abcdef");
}

#[test]
fn reset_at_half_reconnects_with_range() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
        fn host_reconnect_fixture(p: *const core::ffi::c_char);
        fn host_fixture_request() -> *const core::ffi::c_char;
        fn host_fixture_connects() -> i32;
    }
    unsafe {
        host_receive_fixture(c"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".as_ptr(),104);
        host_reconnect_fixture(c"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndef".as_ptr());
    }
    let result = http::download_install("http://fixture/reset-half", "sdmc:/switch/reset-half", &mut [0;3], 100);
    let request = unsafe { std::ffi::CStr::from_ptr(host_fixture_request()) }.to_str().unwrap().to_owned();
    let connects = unsafe { host_fixture_connects() };
    unsafe { host_reconnect_fixture(core::ptr::null()); host_receive_fixture(core::ptr::null(),0); }
    assert_eq!(result, Ok(6));
    assert_eq!(connects,2);
    assert!(request.contains("Range: bytes=3-\r\n"));
    assert_eq!(std::fs::read("build/host-sd/switch/reset-half").unwrap(),b"abcdef");
}

#[test]
fn failed_install_keeps_partial_and_second_install_resumes() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_bytes(p: *const u8, n: usize, error: i32);
        fn host_fixture_request() -> *const core::ffi::c_char;
    }
    let body = package();
    let prefix = 100;
    let mut first = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",body.len()).into_bytes();
    first.extend_from_slice(&body[..prefix]);
    unsafe { host_reset(0); host_receive_bytes(first.as_ptr(),first.len(),104); }
    let failed = install::install("http://fixture/install-twice",5);
    unsafe { host_receive_bytes(core::ptr::null(),0,0); }
    assert_eq!(failed,Err(Error("network receive",104)));
    assert_eq!(std::fs::read("build/host-sd/switch/.install.tmp.nsp").unwrap(),body[..prefix]);
    let mut second = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",body.len()-prefix,prefix,body.len()-1,body.len()).into_bytes();
    second.extend_from_slice(&body[prefix..]);
    unsafe { host_receive_bytes(second.as_ptr(),second.len(),104); }
    let completed = install::install("http://fixture/install-twice",5);
    let request = unsafe { std::ffi::CStr::from_ptr(host_fixture_request()) }.to_str().unwrap().to_owned();
    unsafe { host_receive_bytes(core::ptr::null(),0,0); }
    assert!(completed.is_ok(),"{completed:?}");
    assert!(request.contains("Range: bytes=100-\r\n"));
    assert!(!std::path::Path::new("build/host-sd/switch/.install.tmp.nsp").exists());
}

#[test]
fn transient_receive_stall_keeps_install_prefix() {
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe extern "C" {
        fn host_receive_fixture(p: *const core::ffi::c_char, error: i32);
        fn host_receive_storm(at: usize, count: i32);
        fn host_receive_step(ms: u64);
        fn host_clock_offset(ms: u64);
    }
    let header = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n";
    let response = std::ffi::CString::new(format!("{header}abcdef")).unwrap();
    unsafe {
        host_clock_offset(0);
        host_receive_fixture(response.as_ptr(),104);
        host_receive_storm(header.len()+3,100);
        host_receive_step(1000);
    }
    budget::begin();
    let result = http::download_install("http://fixture/stalled", "sdmc:/switch/stalled", &mut [0;3],100);
    budget::end();
    unsafe {
        host_receive_storm(0,0);
        host_receive_step(0);
        host_clock_offset(0);
        host_receive_fixture(core::ptr::null(),0);
    }
    assert_eq!(result,Err(Error("operation wall-clock budget",110)));
    assert_eq!(std::fs::read("build/host-sd/switch/stalled").unwrap(),b"abc");
}

#[test]
fn install_writes_renew_budget_past_ten_grace_windows_and_stall_expires() {
    unsafe extern "C" {
        fn host_install_write_step(ms: u64);
        fn host_install_write_elapsed() -> u64;
        fn host_clock_offset(ms: u64);
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe { host_reset(0); host_clock_offset(0); host_install_write_step(200); }
    std::fs::write("build/host-sd/switch/.install.tmp.nsp", package()).unwrap();
    // Exercise extraction, SYSTEM staging and NCM writes without a download.
    let mut chunk = vec![0; 2048];
    budget::begin();
    let result = install::install_downloaded(5, &mut chunk);
    let elapsed = unsafe { host_install_write_elapsed() };
    let expired = budget::expired();
    budget::end();
    unsafe { host_install_write_step(0); host_clock_offset(0); }
    assert_eq!(result, Ok(0x0100123400000000));
    assert!(elapsed > 10 * budget::GRACE_MS);
    assert!(!expired);
    let mut percentages = Vec::new();
    log::dump(1000, |line| {
        if let Some(pct) = line.strip_prefix(b"install: writing contents pct=") {
            percentages.push(std::str::from_utf8(pct).unwrap().parse::<u32>().unwrap());
        }
    });
    assert!(percentages.ends_with(&(0..=100).step_by(5).collect::<Vec<_>>()));

    std::fs::write("build/host-sd/switch/.install.tmp.nsp", package()).unwrap();
    unsafe { host_reset(0); host_install_write_step(budget::GRACE_MS + 1); }
    budget::begin();
    let result = install::install_downloaded(5, &mut chunk);
    let expired = budget::expired();
    budget::end();
    unsafe { host_install_write_step(0); host_clock_offset(0); }
    assert_eq!(result, Err(Error("operation wall-clock budget", 110)));
    assert!(expired);
}

#[test]
fn nro_bind_failure_waits_five_seconds_then_takes_over() {
    unsafe extern "C" {
        fn host_edition(nro: i32);
        fn host_listen_failure(error: i32);
        fn host_listener_fixture(enabled: i32, client: i32, error: i32);
        fn host_virtual_clock(enabled: i32);
        fn host_virtual_ms() -> u64;
        fn host_last_listen_ms() -> u64;
        fn host_listener_count(closes: i32) -> i32;
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe { host_edition(1); host_listen_failure(48); host_virtual_clock(1); }
    let opens = unsafe { host_listener_count(0) };
    let mut listener = -1;
    protocol::test_serve_step(&mut listener);
    let failed = listener;
    // The NRO edition retries a failed bind no sooner than five seconds later: the wait is
    // counted in 100 ms virtual steps, with no second listen attempt inside it.
    let waited = unsafe { host_virtual_ms() };
    assert!(waited >= 5000, "retry was too fast: {waited} virtual ms");
    assert_eq!(unsafe { host_last_listen_ms() }, 0, "listen must precede the wait");
    assert_eq!(unsafe { host_listener_count(0) }, opens + 1, "no retry inside the wait");
    unsafe { host_virtual_clock(0); host_listen_failure(0); host_listener_fixture(1, -1, 11); }
    protocol::test_serve_step(&mut listener);
    let took_over = listener >= 0;
    unsafe {
        if listener >= 0 { ffi::sa_listener_close(listener); }
        host_listener_fixture(0, -1, 0);
        host_edition(0);
    }
    assert_eq!(failed, -48);
    assert!(took_over);
}

#[test]
fn rm_exact_file_and_guards() {
    use std::{io::{BufRead, BufReader}, os::unix::{io::IntoRawFd, net::UnixStream}};
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    protocol::test_session(server.into_raw_fd());
    let mut reader = BufReader::new(client);
    protocol::test_file_line("put switch/rm-roundtrip 0");
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "put: ok 0\r\n");
    std::fs::create_dir_all("build/host-sd/switch/rm-directory").unwrap();
    for (cmd, expected) in [
        ("rm switch/rm-roundtrip extra", "rm: error usage\r\n"),
        ("rm", "rm: error usage\r\n"),
        ("rm Nintendo/test", "rm: error path not allowed\r\n"),
        ("rm switch/../test", "rm: error path not allowed\r\n"),
        ("rm sdmc:/switch/rm-roundtrip", "rm: ok\r\n"),
    ] {
        protocol::test_file_line(cmd);
        line.clear(); reader.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
    }
    assert!(!std::path::Path::new("build/host-sd/switch/rm-roundtrip").exists());
    protocol::test_file_line("rm switch/rm-directory");
    line.clear(); reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("rm: error rc="));
    assert!(std::path::Path::new("build/host-sd/switch/rm-directory").is_dir());
    protocol::test_session(-1);
}

struct DumpMock { fail: bool, notik: bool }
impl DumpMock {
    fn item()->dump::Item {let mut name=util::Text::new();name.push(b"00112233445566778899aabbccddeeff.cnmt.nca").unwrap();dump::Item {name,size:4*1024*1024+31,id:[1;16]}}
}
impl dump::Backend for DumpMock {
    fn catalog(&mut self,title:u64,out:&mut dump::Catalog)->util::Result<bool> {
        if title!=0x0100000000000000{return Err(Error("mock title missing",2));}
        out.push(Self::item())?;Ok(self.notik)
    }
    fn read(&mut self,_:&dump::Item,off:u64,bytes:&mut[u8])->util::Result {
        assert!(bytes.len()<=4*1024*1024);
        if self.fail{return Err(Error("mock IPC read failure",9));}
        for (i,b) in bytes.iter_mut().enumerate(){*b=((off+i as u64)%251) as u8;}Ok(())
    }
}
fn verify_mock_dump(path:&str) {
    let mut out=io::File::open(path,false).unwrap();let p=install::Pfs::open(&mut out).unwrap();assert_eq!(p.count,1);
    let e=p.entry(0).unwrap();assert_eq!(e.name,DumpMock::item().name.str());assert_eq!(e.size,DumpMock::item().size);
    let mut buf=vec![0;65536];let mut off=0;
    while off<e.size {let n=(e.size-off).min(buf.len() as u64) as usize;out.read(e.off+off,&mut buf[..n]).unwrap();for(i,b) in buf[..n].iter().enumerate(){assert_eq!(*b,((off+i as u64)%251) as u8);}off+=n as u64;}
}
#[test]
fn dump_mock_pipeline_paths_and_cleanup() {
    let _guard=SERIAL.lock().unwrap();setup();
    for bad in ["sdmc:/atmosphere/a.nsp","/switch/../a","/switch/a..b","sdmc:/switch/","nand:/switch/a","/switch/a\\b"] {assert!(dump::path(1,Some(bad)).is_err(),"{bad}");}
    assert_eq!(dump::path(1,None).unwrap().str(),"sdmc:/switch/dump/0000000000000001.nsp");
    let mut lines=Vec::new();
    dump::run(&mut DumpMock {fail:false,notik:true},0x0100000000000000,Some("/switch/dump/mock.nsp"),&mut|s|lines.push(s.to_owned())).unwrap();
    assert!(lines.last().unwrap().ends_with(" notik"));verify_mock_dump("sdmc:/switch/dump/mock.nsp");assert_eq!(install::progress().0,3);
    assert_eq!(dump::run(&mut DumpMock {fail:true,notik:false},0x0100000000000000,Some("/switch/dump/fail.nsp"),&mut |_|{}),Err(Error("mock IPC read failure",9)));
    assert!(!std::path::Path::new("build/host-sd/switch/dump/fail.nsp").exists());assert_eq!(install::progress().0,4);
}
#[test]
fn dump_socketpair_command_progress_status() {
    use std::{io::{BufRead,BufReader},os::unix::{net::UnixStream,io::IntoRawFd},time::Duration};
    let _guard=SERIAL.lock().unwrap();setup();
    unsafe extern "C" {fn host_listener_fixture(enabled:i32,client:i32,error:i32);}
    protocol::test_session(-1);protocol::test_worker_start();
    let (server,mut client)=UnixStream::pair().unwrap();
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    unsafe {host_listener_fixture(1,server.into_raw_fd(),0);}
    assert!(protocol::test_listener_step(-1));
    let worker=std::thread::spawn(|| {dump::test_backend(Box::new(DumpMock{fail:false,notik:false}));protocol::worker(core::ptr::null_mut());});
    let lane=std::thread::spawn(||protocol::test_client_once(0));
    let mut reader=BufReader::new(client.try_clone().unwrap());
    client.write_all(b"dump 0100000000000000 /switch/dump/test.nsp\r\n").unwrap();
    let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
        let mut lines=Vec::new();
        loop {let mut s=String::new();assert!(reader.read_line(&mut s).unwrap()>0);let done=s.starts_with("dump: ok");assert!(!s.contains("error"),"{s}");lines.push(s);if done{break;}}
        assert_eq!(lines[0],"dump: starting\r\n");assert!(lines.iter().any(|s|s.starts_with("status: writing rx=")&&s.contains("pct=")));
        // The done phase is committed after the final emit; wait for worker completion.
        for _ in 0..100 {if install::progress().0==3{break;}std::thread::sleep(Duration::from_millis(1));}
        client.write_all(b"status\r\n").unwrap();let mut s=String::new();reader.read_line(&mut s).unwrap();assert!(s.starts_with("status: done rx="),"{s}");assert!(s.contains("pct=100.0"));
        verify_mock_dump("sdmc:/switch/dump/test.nsp");
    }));
    client.shutdown(std::net::Shutdown::Both).unwrap();lane.join().unwrap();protocol::test_worker_stop();worker.join().unwrap();protocol::test_session(-1);unsafe{host_listener_fixture(0,-1,0);}
    result.unwrap();
}

#[test]
fn dump_progress_renews_budget_and_stall_expires() {
    unsafe extern "C" { fn host_clock_offset(ms:u64); }
    struct Timed { elapsed:u64, step:u64 }
    impl dump::Backend for Timed {
        fn catalog(&mut self,_:u64,_:&mut dump::Catalog)->util::Result<bool>{Ok(true)}
        fn read(&mut self,_:&dump::Item,_:u64,bytes:&mut[u8])->util::Result {
            bytes.fill(7);self.elapsed+=self.step;unsafe{host_clock_offset(self.elapsed);}Ok(())
        }
    }
    let _guard=SERIAL.lock().unwrap();setup();
    let mut item=DumpMock::item();item.size=4*1024*1024*12;
    for (step,success) in [(29000,true),(30001,false)] {
        unsafe{host_clock_offset(0);}budget::begin();
        let mut out=io::File::open("sdmc:/switch/dump-budget.nsp",true).unwrap();
        let result=dump::pack(&mut Timed{elapsed:0,step},&[item],0,&mut out,&mut |_|{});
        let expired=budget::expired();budget::end();unsafe{host_clock_offset(0);}
        assert_eq!(result.is_ok(),success);assert_eq!(expired,!success);
        if !success {assert_eq!(result,Err(Error("operation wall-clock budget",110)));}
    }
}

#[test]
fn dump_error_clears_pending_queue_and_worker_accepts_next_job() {
    use std::{io::{BufRead,BufReader},os::unix::{net::UnixStream,io::AsRawFd}};
    let _guard=SERIAL.lock().unwrap();setup();
    let (server,client)=UnixStream::pair().unwrap();client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    dump::test_backend(Box::new(DumpMock {fail:true,notik:false}));
    protocol::test_receive("dump 0100000000000000 /switch/dump/recover.nsp");protocol::test_receive("ps");
    protocol::test_run_one();
    let mut reader=BufReader::new(client);let mut lines=Vec::new();
    for _ in 0..3 {let mut s=String::new();reader.read_line(&mut s).unwrap();lines.push(s);}
    assert_eq!(lines[0],"dump: starting\r\n");assert!(lines[1].starts_with("dump: error mock IPC read failure"));assert!(lines[2].contains("queue cleared"));
    protocol::test_receive("ps");protocol::test_run_one();
    loop {let mut s=String::new();reader.read_line(&mut s).unwrap();assert!(s.starts_with("ps: "));if s=="ps: end\r\n" {break;}}
    protocol::test_session(-1);
}

#[test]
fn idle_client_is_kicked_and_watchdog_recreates_listener() {
    use std::{io::Read, os::unix::{io::IntoRawFd, net::UnixStream}, time::Duration};
    unsafe extern "C" {
        fn host_listener_fixture(enabled:i32, client:i32, error:i32);
        fn host_listener_health_failure(bad:i32);
    }
    let _guard=SERIAL.lock().unwrap();
    setup();
    let mut listener=-1;
    for partial in [b"".as_slice(),b"pi".as_slice()] {
        let (server,mut client)=UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        unsafe { host_listener_fixture(1,server.into_raw_fd(),11); }
        protocol::test_serve_step(&mut listener);
        let lane=std::thread::spawn(|| protocol::test_client_timeout(0,40));
        client.write_all(partial).unwrap();
        let mut b=[0];
        assert_eq!(client.read(&mut b).unwrap(),0);
        lane.join().unwrap();
    }
    // Healthy probes preserve ownership; failed probes force a fresh listener.
    protocol::listener_check(crate::util::now_ms());
    unsafe { host_listener_health_failure(1); }
    protocol::listener_check(crate::util::now_ms());
    protocol::test_serve_step(&mut listener);
    unsafe { host_listener_health_failure(0); }
    assert!(listener>=0);
    // Mock time exercises the stalled accept heartbeat independently of health.
    protocol::listener_check(crate::util::now_ms()+60_001);
    protocol::test_serve_step(&mut listener);
    assert!(listener>=0);
    unsafe { ffi::sa_listener_close(listener); host_listener_fixture(0,-1,0); }
}

#[test]
fn io_remove_propagates_missing_file_error() {
    let _guard=SERIAL.lock().unwrap();
    setup();
    let err=crate::io::remove("sdmc:/switch/nonexistent-remove-132").unwrap_err();
    assert_eq!(err.0,"remove file");
    assert_ne!(err.1,0);
    assert!(crate::io::remove(&"x".repeat(800)).is_err());
}

#[test]
fn stage_spans_throttle_progress_and_record_bytes() {
    let _guard=SERIAL.lock().unwrap();
    unsafe extern "C" { fn host_clock_offset(ms:u64); }
    unsafe { host_clock_offset(0); }
    let mut span=log::Span::new("dump",0x0100123456789000,"fixture-read");
    for _ in 0..100 { span.progress(381,1000); }
    unsafe { host_clock_offset(30001); }
    span.progress(381,1000);
    for _ in 0..100 { span.progress(400,1000); }
    drop(span);
    unsafe { host_clock_offset(0); }
    let mut lines=Vec::new();
    log::dump(1000,|line| {
        let s=String::from_utf8_lossy(line).into_owned();
        if s.contains("phase=fixture-read") {lines.push(s);}
    });
    assert_eq!(lines.len(),2);
    assert_eq!(lines[0],"span op=dump title=0100123456789000 phase=fixture-read progress=38.1%");
    assert!(lines[1].contains(" t=300"));
    assert!(lines[1].ends_with(" bytes=400"));
}

#[test]
fn stage_span_skips_dead_logger_and_watchdog_reports_stalled_stage() {
    let _guard=SERIAL.lock().unwrap();
    unsafe extern "C" {fn host_log_disabled(disabled:i32); fn host_clock_offset(ms:u64);}
    unsafe {host_log_disabled(1);}
    let mut disabled=log::Span::new("dump",0x133,"disabled-stage");
    disabled.progress(1,2);drop(disabled);
    unsafe {host_log_disabled(0); host_clock_offset(0);}
    let span=log::Span::new("dump",0x133,"content-read");
    unsafe {host_clock_offset(30001);}
    log::span_tick();log::span_tick();
    drop(span);
    unsafe {host_clock_offset(0);}
    let mut progress=0;
    log::dump(1000,|line| {
        let line=String::from_utf8_lossy(line);
        assert!(!line.contains("disabled-stage"));
        if line.contains("title=0000000000000133") && line.contains("progress=") {progress+=1;}
    });
    assert_eq!(progress,1);
}

#[test]
fn controller_chords_and_connection_lifecycle() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::IntoRawFd, net::UnixStream},
        time::Duration,
    };
    unsafe extern "C" {
        fn host_listener_fixture(enabled: i32, client: i32, error: i32);
        fn host_reboot_reset();
        fn host_reboot_stat(n: i32) -> i32;
    }
    let _guard = SERIAL.lock().unwrap();
    unsafe { host_pad_reset(); host_reboot_reset(); }
    protocol::test_session(-1);
    protocol::test_worker_start();
    let worker = std::thread::spawn(|| protocol::worker(core::ptr::null_mut()));
    let admit = |slot| {
        let (server, client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        unsafe { host_listener_fixture(1, server.into_raw_fd(), 0); }
        assert!(protocol::test_listener_step(-1));
        let lane = std::thread::spawn(move || protocol::test_client_once(slot));
        (BufReader::new(client), lane)
    };
    let command = |client: &mut BufReader<UnixStream>, cmd: &str, expected: &str| {
        write!(client.get_mut(), "{cmd}\r\n").unwrap();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end_matches("\r\n"), expected);
    };
    let events = || (0..unsafe { host_pad_count() })
        .map(|i| unsafe { host_pad_event(i) }).collect::<Vec<_>>();

    let (mut owner, owner_lane) = admit(0);
    let (mut peer, peer_lane) = admit(1);
    unsafe { host_pad_fail(123, 0, 0); }
    command(&mut owner, "controller connect", "controller: error connect HDLS rc=123");
    command(&mut owner, "ping", "pong");
    command(&mut owner, "controller connect", "controller: connected");
    command(&mut owner, "controller connect", "controller: connected");
    command(&mut owner, "controller status", "controller: connected");
    command(&mut peer, "controller status", "controller: busy");
    for cmd in ["controller connect", "controller tap A", "controller disconnect"] {
        command(&mut peer, cmd, "controller: error owned by another client rc=0");
    }
    for (chord, error) in [("HOME", "unknown button"), ("A++B", "unknown button"), ("A+A", "duplicate button")] {
        command(&mut owner, &format!("controller tap {chord}"), &format!("controller: error {error} rc=0"));
    }
    for duration in ["0", "19", "251", "+20", "0x20", "18446744073709551616"] {
        command(&mut owner, &format!("controller tap A {duration}"), "controller: error duration must be 20..250 ms rc=0");
    }
    command(&mut owner, "controller tap A 20 extra",
        "controller: error usage: controller connect|status|tap BUTTON[+BUTTON...] [MS]|disconnect rc=0");
    assert_eq!(events(), [0]);

    command(&mut owner, "controller tap L+R 20", "controller: ok");
    command(&mut owner, "controller tap L+DDOWN+RS", "controller: ok");
    assert_eq!(events(), [0, 0xc0, 0, 0x8060, 0]);
    unsafe { host_pad_fail(0, 42, 1); }
    command(&mut owner, "controller tap A 20", "controller: error write pressed HDLS state rc=42");
    assert_eq!(&events()[5..], [1, 0, 0]);
    assert_eq!(unsafe { host_pad_connected() }, 0);
    command(&mut owner, "controller connect", "controller: connected");
    unsafe { host_pad_fail(0, 43, 0); }
    command(&mut owner, "controller tap B 20", "controller: error write neutral HDLS state rc=43");
    assert_eq!(&events()[8..], [0, 2, 0, 0]);
    command(&mut owner, "controller connect", "controller: connected");
    command(&mut owner, "controller disconnect", "controller: disconnected");
    command(&mut owner, "controller connect", "controller: connected");
    command(&mut owner, "quit", "quit: ok");
    owner_lane.join().unwrap();
    assert!(wait_for(1000, || unsafe { host_pad_connected() == 0 }));

    // Reuse the socket lane with a fresh connection ID. No owner or mask is inherited.
    let (mut replacement, replacement_lane) = admit(0);
    command(&mut replacement, "controller tap A", "controller: error connect first rc=0");
    command(&mut replacement, "controller connect", "controller: connected");
    let count = unsafe { host_pad_count() };
    replacement.get_mut().write_all(b"controller tap DLEFT 250\r\n").unwrap();
    assert!(wait_for(1000, || unsafe { host_pad_count() > count }));
    drop(replacement);
    replacement_lane.join().unwrap();
    assert!(wait_for(1000, || unsafe { host_pad_connected() == 0 }));
    assert_eq!(&events()[count as usize..], [0x1000, 0, 0]);

    command(&mut peer, "controller connect", "controller: connected");
    command(&mut peer, "reboot", "reboot: ok");
    peer_lane.join().unwrap();
    assert!(wait_for(2000, || unsafe { host_reboot_stat(0) == 1 }));
    protocol::test_worker_stop();
    worker.join().unwrap();
    unsafe { host_listener_fixture(0, -1, 0); host_pad_reset(); }
}

#[test]
fn reboot_receipt_and_eof_precede_delayed_bpc() {
    use std::os::unix::{io::IntoRawFd, net::UnixStream};
    use std::time::{Duration, Instant};
    unsafe extern "C" {
        fn host_reboot_reset();
        fn host_reboot_stat(n: i32) -> i32;
    }
    let _guard = SERIAL.lock().unwrap();
    unsafe { host_reboot_reset(); }
    let (server, mut client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    protocol::test_session(server.into_raw_fd());
    // Exercise the real command dispatch and production 500ms delay.
    protocol::test_receive("reboot");
    let worker = std::thread::spawn(protocol::test_run_one);
    let mut receipt = String::new();
    client.read_to_string(&mut receipt).unwrap();
    let eof = Instant::now();
    assert_eq!(receipt, "reboot: ok\r\n");
    assert_eq!(unsafe { host_reboot_stat(1) }, 1);
    assert_eq!(unsafe { host_reboot_stat(0) }, 0);
    worker.join().unwrap();
    assert!(eof.elapsed() >= Duration::from_millis(400));
    assert_eq!(unsafe { host_reboot_stat(0) }, 1);
    let mut logged = String::new();
    log::dump(1000, |s| logged.push_str(core::str::from_utf8(s).unwrap()));
    assert!(logged.contains("reboot: bpc returned rc=91"));
}

#[test]
fn reboot_rejects_arguments_and_failed_audit_without_bpc() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::{io::IntoRawFd, net::UnixStream};
    unsafe extern "C" {
        fn host_reboot_reset();
        fn host_reboot_stat(n: i32) -> i32;
        fn host_reboot_log_failure(rc: i32);
    }
    let _guard = SERIAL.lock().unwrap();
    unsafe { host_reboot_reset(); }
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    let fd = server.into_raw_fd();
    protocol::test_session(fd);
    let mut client = BufReader::new(client);
    for (command, expected) in [
        ("reboot extra", "usage: reboot"),
        ("reboot", "persist reboot request"),
    ] {
        unsafe { host_reboot_log_failure(73); }
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert!(line.contains(expected), "{line}");
        assert!(!line.contains("reboot: ok"));
        assert_eq!(unsafe { host_reboot_stat(0) }, 0);
    }
    unsafe { host_close(fd); host_reboot_reset(); }
}

#[test]
fn listener_owner_protocol_faults_backoff_and_heartbeat_independence() {
    use std::{net::TcpStream, time::Duration};
    unsafe extern "C" {
        fn host_audit_count()->i32;
        fn host_audit_field(i:i32,field:i32)->u64;
        fn host_heartbeat_stop(stop:i32);
        fn host_heartbeat_fd()->i32;
        fn host_heartbeat_error()->i32;
        fn host_heartbeat_health_failure(bad:i32);
        fn host_virtual_clock(enabled:i32);
        fn host_virtual_ms()->u64;
        fn host_last_listen_ms()->u64;
        fn host_listen_time(i:i32)->u64;
        fn host_sleep_hook(hook:Option<extern "C" fn()>);
        fn host_listener_fixture(enabled:i32, client:i32, error:i32);
        fn host_listen_failure(error:i32);
        fn host_listener_health_failure(bad:i32);
        fn host_listener_count(closes:i32)->i32;
        fn host_listen_hook(hook:Option<extern "C" fn()>);
    }
    static WAIT_OPENS:core::sync::atomic::AtomicI32=core::sync::atomic::AtomicI32::new(0);
    extern "C" fn during_wait() {
        during_build();
        assert_eq!(unsafe{host_listener_count(0)},WAIT_OPENS.load(core::sync::atomic::Ordering::SeqCst),"request interrupted backoff");
    }
    extern "C" fn during_build() {
        protocol::test_rebuild_request(protocol::test_recovery_snapshot().0);
    }
    // Release SERIAL before reporting an unavailable environment: no poison cascade.
    let _guard=SERIAL.lock().unwrap();
    let probe=unsafe{ffi::sa_heartbeat_listen()};
    if probe<0 {
        drop(_guard);
        panic!("SKIP: real TCP 6001 bind unavailable (rc={probe}); required validation FAILED");
    }
    unsafe{ffi::sa_heartbeat_close(probe);}
    setup();
    unsafe {host_listener_fixture(1,-1,11);host_listen_failure(0);}
    let mut fd=-1;
    protocol::test_serve_step(&mut fd);
    let initial=protocol::test_recovery_snapshot().0;
    let closes=unsafe{host_listener_count(1)};
    let old_fd=fd;
    let audit_start=unsafe{host_audit_count()};
    let owner=unsafe{ffi::sa_thread_id()};
    unsafe{host_heartbeat_stop(0);}
    let hb=std::thread::spawn(||heartbeat::serve(core::ptr::null_mut()));
    fn pong() {
        let mut c=(0..100).find_map(|_|match TcpStream::connect("127.0.0.1:6001") {
            Ok(c)=>Some(c),Err(_)=>{std::thread::sleep(Duration::from_millis(5));None}
        }).expect("6001 listener");
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        c.write_all(b"p").unwrap();let mut bytes=[0;5];c.read_exact(&mut bytes).unwrap();assert_eq!(&bytes,b"pong\n");
        assert_eq!(c.read(&mut [0]).unwrap(),0,"heartbeat client must close after pong");
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(unsafe{host_heartbeat_error()},0,"SKIP: real TCP 6001 bind unavailable; required validation FAILED (no skip-as-pass)");
    pong();
    let hb_fd=unsafe{host_heartbeat_fd()};
    for _ in 0..8 { pong(); assert_eq!(unsafe{host_heartbeat_fd()},hb_fd); }
    // Watchdog cannot close even when invoked on another thread; duplicate
    // requests coalesce into one owner transition.
    std::thread::spawn(||{
        protocol::listener_check(util::now_ms()+60001);
        protocol::listener_check(util::now_ms()+60002);
    }).join().unwrap();
    assert_eq!(unsafe{host_listener_count(1)},closes);

    unsafe {host_listen_hook(Some(during_build));}
    protocol::test_serve_step(&mut fd);
    assert_eq!(unsafe{host_listener_count(1)},closes+1);
    assert_eq!(protocol::test_recovery_snapshot().0,initial+1);
    let events=(audit_start..unsafe{host_audit_count()}).filter(|&i|unsafe{host_audit_field(i,1)}==old_fd as u64).collect::<std::vec::Vec<_>>();
    assert_eq!(events.len(),1);
    assert_eq!(unsafe{host_audit_field(events[0],0)},1);
    assert_eq!(unsafe{host_audit_field(events[0],2)},owner);
    pong();
    // The request made inside sa_listen is still pending after publication.
    protocol::test_serve_step(&mut fd);
    assert_eq!(unsafe{host_listener_count(1)},closes+2);
    let current=protocol::test_recovery_snapshot().0;
    protocol::test_rebuild_request(initial);
    protocol::test_serve_step(&mut fd);
    assert_eq!(protocol::test_recovery_snapshot().0,current);
    assert_eq!(unsafe{host_listener_count(1)},closes+2);
    pong();
    // A connection accepted by an older generation cannot confirm this one.
    {
        use std::os::unix::{net::UnixStream,io::IntoRawFd};
        let (server,mut client)=UnixStream::pair().unwrap();
        let server_fd=server.into_raw_fd();
        protocol::test_session(server_fd);
        fn confirmations(g:u64)->usize {
            let needle=std::format!("event=application-reply generation={g} ");
            let mut count=0;log::dump(1000,|p|if std::str::from_utf8(p).unwrap().contains(&needle){count+=1;});count
        }
        let baseline=confirmations(current);
        protocol::test_ping_generation(initial);
        let mut bytes=[0;6];client.read_exact(&mut bytes).unwrap();
        assert_eq!(confirmations(current),baseline);
        protocol::test_ping_generation(current);client.read_exact(&mut bytes).unwrap();
        protocol::test_ping_generation(current);client.read_exact(&mut bytes).unwrap();
        assert_eq!(confirmations(current),baseline+1);
        protocol::test_session(-1);
        unsafe{host_close(server_fd);}
    }
    // Owner metadata failure and hard accept failure both recreate locally.
    unsafe{host_listener_health_failure(1);}
    protocol::test_serve_step(&mut fd);
    unsafe{host_listener_health_failure(0);host_listener_fixture(1,-1,9);}
    protocol::test_serve_step(&mut fd);assert_eq!(fd,-1);
    for (reason,rc) in [("owner-network-health",-9),("accept-error",-9)] {
        let needle=std::format!("event=request reason={reason} rc={rc} errno=9");
        let mut found=false;log::dump(1000,|p|if std::str::from_utf8(p).unwrap().contains(&needle){found=true;});
        assert!(found,"missing recovery error: {needle}");
    }
    unsafe{host_listener_fixture(1,-1,11);host_listen_failure(48);}
    unsafe{host_virtual_clock(1);host_sleep_hook(Some(during_wait));}
    let mut cumulative=0;
    for delay in [250,500,1000,2000,4000,8000,16000,30000,30000] {
        let before=unsafe{host_virtual_ms()};
        let opens=unsafe{host_listener_count(0)};
        WAIT_OPENS.store(opens+1,core::sync::atomic::Ordering::SeqCst);
        protocol::test_serve_step(&mut fd);assert_eq!(fd,-48);
        assert_eq!(unsafe{host_last_listen_ms()},before);
        cumulative+=delay;
        assert_eq!(unsafe{host_virtual_ms()},cumulative);
        assert_eq!(unsafe{host_virtual_ms()}-before,delay);
        assert_eq!(unsafe{host_listener_count(0)},opens+1);
        pong();
    }
    for (i,time) in [0,250,750,1750,3750,7750,15750,31750,61750].iter().enumerate() {
        assert_eq!(unsafe{host_listen_time(i as i32)},*time);
    }
    unsafe{host_sleep_hook(None);host_virtual_clock(0);}
    unsafe{host_listen_failure(0);}
    protocol::test_serve_step(&mut fd);assert!(fd>=0);
    assert_eq!(protocol::test_recovery_snapshot().3,250);
    pong();
    for i in audit_start..unsafe{host_audit_count()} {
        assert_ne!(unsafe{host_audit_field(i,1)},hb_fd as u64,"6000 recovery touched 6001 listener");
    }
    // Watchdog only requests; heartbeat owner closes and rebuilds its own lane.
    let audit=unsafe{host_audit_count()};
    unsafe{host_heartbeat_health_failure(1);}
    heartbeat::check();
    unsafe{host_heartbeat_health_failure(0);}
    for _ in 0..200 {
        if (audit..unsafe{host_audit_count()}).any(|i|unsafe{host_audit_field(i,1)}==hb_fd as u64){break;}
        std::thread::sleep(Duration::from_millis(5));
    }
    let events=(audit..unsafe{host_audit_count()}).filter(|&i|unsafe{host_audit_field(i,1)}==hb_fd as u64).collect::<std::vec::Vec<_>>();
    assert_eq!(events.len(),1,"health failure must close once");
    assert_eq!(unsafe{host_audit_field(events[0],0)},1);
    assert_ne!(unsafe{host_audit_field(events[0],2)},owner);
    pong();
    unsafe{host_heartbeat_stop(1);}
    hb.join().unwrap();
    unsafe{host_heartbeat_stop(0);ffi::sa_listener_close(fd);host_listener_fixture(0,-1,0);}
}

#[test]
fn heartbeat_owner_closes_untracked_clients_without_touching_listener_or_files() {
    use std::os::unix::{net::UnixStream, io::IntoRawFd};
    unsafe extern "C" { fn fcntl(fd:i32, cmd:i32, ...)->i32; }
    let _guard=SERIAL.lock().unwrap();
    let file=std::fs::File::open("Cargo.toml").unwrap();
    use std::os::fd::AsRawFd;
    unsafe { ffi::close(file.as_raw_fd()); }
    assert!(unsafe{fcntl(file.as_raw_fd(),1)}>=0,"registry close must preserve unknown files");
    let (listener,_peer)=UnixStream::pair().unwrap();
    for _ in 0..256 {
        let (server,mut client)=UnixStream::pair().unwrap();
        let fd=server.into_raw_fd();
        client.write_all(b"x").unwrap();
        heartbeat::reply(fd);
        let mut pong=[0;5];client.read_exact(&mut pong).unwrap();
        assert_eq!(&pong,b"pong\n");
        assert_eq!(client.read(&mut [0]).unwrap(),0);
        assert_eq!(unsafe{fcntl(fd,1)},-1,"accepted fd leaked");
        assert!(unsafe{fcntl(listener.as_raw_fd(),1)}>=0);
    }
}

#[test]
fn heartbeat_nonblocking_failures_close_owned_descriptors() {
    let _guard=SERIAL.lock().unwrap_or_else(|e|e.into_inner());
    use std::os::unix::{net::UnixStream,io::IntoRawFd};
    unsafe extern "C" {
        fn host_heartbeat_run();
        fn host_heartbeat_nonblocking_failure(error:i32);
        fn host_listener_fixture(enabled:i32,client:i32,error:i32);
        fn host_audit_count()->i32;
        fn host_audit_field(i:i32,field:i32)->u64;
    }
    // Isolate fixture TLS and avoid binding in this fault-path test.
    std::thread::spawn(|| unsafe {
        host_heartbeat_run();
        host_heartbeat_nonblocking_failure(13);
        let audit=host_audit_count();
        assert_eq!(ffi::sa_heartbeat_listen(),-13);
        assert_eq!(host_audit_count(),audit+1);
        assert_eq!(host_audit_field(audit,0),1);
        let (server,_peer)=UnixStream::pair().unwrap();
        let fd=server.into_raw_fd();
        host_listener_fixture(1,fd,0);
        let audit=host_audit_count();
        assert_eq!(ffi::sa_heartbeat_accept(-1),-1);
        assert_eq!(ffi::sa_errno(),13);
        assert_eq!(host_audit_count(),audit+1);
        assert_eq!(host_audit_field(audit,1),fd as u64);
        host_heartbeat_nonblocking_failure(0);
        host_listener_fixture(0,-1,0);
    }).join().unwrap();
}

#[test]
fn screenshot_wire_success_errors_and_fetch() {
    use std::{io::{BufRead, BufReader, Read}, os::unix::{io::AsRawFd, net::UnixStream}};
    extern "C" { fn host_shot_fixture(rc:u32, stage:u32, size:u64); }
    let _guard=SERIAL.lock().unwrap();
    setup();
    let (server,client)=UnixStream::pair().unwrap();
    client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut reader=BufReader::new(client);
    let mut jpeg=vec![0x42;300000]; // Above the old cat limit.
    jpeg[..2].copy_from_slice(&[0xff,0xd8]);
    jpeg[299998..].copy_from_slice(&[0xff,0xd9]);
    let mut hash=md5::Md5::new(); hash.update(&jpeg);
    for (rc,stage,size,command,expected) in [
        (0,2,300000,"shot",format!("shot: ok 300000 md5={}\r\n",hash.finish().str())),
        (123,1,0,"shot","shot: error caps:sc initialize rc=123\r\n".into()),
        (456,2,0,"shot","shot: error caps:sc capture rc=456\r\n".into()),
        (0,2,0x80001,"shot","shot: error invalid JPEG size rc=0\r\n".into()),
        (0,2,0,"shot raw","shot: error usage: shot rc=0\r\n".into()),
    ] {
        unsafe { host_shot_fixture(rc,stage,size); }
        protocol::test_receive(command); protocol::test_run_one();
        let mut line=String::new();reader.read_line(&mut line).unwrap();
        assert_eq!(line,expected);
        assert_eq!(std::fs::read("build/host-sd/switch/swagent.jpg").unwrap(),jpeg);
    }
    // Stream concurrently: the framed binary response can exceed socket buffers.
    let fetch=std::thread::spawn(|| protocol::test_file_line("cat /switch/swagent.jpg"));
    let mut line=String::new();reader.read_line(&mut line).unwrap();
    assert_eq!(line,"cat: begin 300000\r\n");
    let mut bytes=vec![0;300000];reader.read_exact(&mut bytes).unwrap();assert_eq!(bytes,jpeg);
    line.clear();reader.read_line(&mut line).unwrap();assert_eq!(line,"cat: end\r\n");
    fetch.join().unwrap();
    std::fs::remove_file("build/host-sd/switch/swagent.jpg").unwrap();
}

#[test]
fn mem_spec_and_len_validation() {
    assert_eq!(mem::parse_spec("main+0x0"), Ok(mem::Spec::Main(0)));
    assert_eq!(mem::parse_spec("main+0X10"), Ok(mem::Spec::Main(0x10)));
    assert_eq!(mem::parse_spec("heap+0x1aF"), Ok(mem::Spec::Heap(0x1af)));
    assert_eq!(mem::parse_spec("abs:0X8000"), Ok(mem::Spec::Abs(0x8000)));
    assert_eq!(
        mem::parse_spec("abs:0x0123456789abcdef"),
        Ok(mem::Spec::Abs(0x0123456789abcdef))
    );
    for bad in ["", "main", "main+", "main+0", "main+0x", "main+0x0x", "main+0x0 ", " main+0x0",
                "heap", "heap+0X", "alias+0x0", "abs", "abs:", "abs:0", "abs:0x", "abs:0xg",
                "abs:0x0123456789abcdef0", "MAIN+0x0", "main+0x12345678901234567"] {
        assert!(mem::parse_spec(bad).is_err(), "{bad}");
    }
    assert_eq!(mem::parse_len("1"), Ok(1));
    assert_eq!(mem::parse_len("16"), Ok(16));
    assert_eq!(mem::parse_len("4194304"), Ok(mem::READ_MAX));
    assert_eq!(mem::parse_len("0x1"), Ok(1));
    assert_eq!(mem::parse_len("0X10"), Ok(16));
    assert_eq!(mem::parse_len("0x400000"), Ok(mem::READ_MAX));
    assert_eq!(mem::parse_len("0"), Err(Error("invalid length", 0)));
    assert_eq!(
        mem::parse_len("4194305"),
        Err(Error("length exceeds limit 4194304", 0))
    );
    assert_eq!(
        mem::parse_len("0x400001"),
        Err(Error("length exceeds limit 4194304", 0))
    );
    for bad in ["", "-1", "+1", "1.5", "0b1", "abc", "0x", "0xg", " 1", "1 ",
                "0x12345678901234567", "18446744073709551616"] {
        assert!(mem::parse_len(bad).is_err(), "{bad}");
    }
    assert!(mem::parse_len("0x1000000000000000").is_err());
}

#[test]
fn mem_attach_status_idempotency_and_detach() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe { host_mem_reset() };
    mem::test_reset();
    unsafe {
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    let ok = "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n";
    let attached =
        "mem: attached pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n";
    for (command, expected, attach_calls, detach_calls) in [
        ("mem", "mem: detached\r\n", 0u32, 0u32),
        ("mem attach", ok, 1, 0),
        ("mem attach", ok, 1, 0),
        ("mem", attached, 1, 0),
        ("mem detach", "mem: ok detached\r\n", 1, 1),
        ("mem", "mem: detached\r\n", 1, 1),
        ("mem detach", "mem: ok detached\r\n", 1, 1),
    ] {
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, expected, "{command}");
        // Idempotent re-attach performs no second C attach and no detach.
        assert_eq!(unsafe { host_mem_stat(0) }, attach_calls, "{command}");
        assert_eq!(unsafe { host_mem_stat(1) }, detach_calls, "{command}");
    }
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    protocol::test_session(-1);
}

#[test]
fn mem_attach_fault_paths() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    for (app_pid, app_rc, app_stage, attach_rc, attach_stage, attach_exit, process_fail, expected) in [
        (100u64, 77u32, 1u32, 0u32, 0u32, 0u32, 0u32, "mem: error initialize pm:dmnt rc=77\r\n"),
        (100, 527, 2, 0, 0, 0, 0, "mem: error no application running rc=527\r\n"),
        (0, 0, 0, 0, 0, 0, 0, "mem: error no application running rc=527\r\n"),
        (456, 0, 0, 0, 0, 0, 0, "mem: error refusing self rc=0\r\n"),
        (456, 0, 0, 0, 0, 0, 1, "mem: error get own pid rc=77\r\n"),
        (100, 0, 0, 0x41001, 1, 0, 0, "mem: error target process exited rc=0\r\n"),
        (100, 0, 0, 0x10201, 1, 0, 0, "mem: error debugger busy rc=66049\r\n"),
        (100, 0, 0, 0xF401, 1, 0, 0, "mem: error debugger busy rc=62465\r\n"),
        (100, 0, 0, 0x10401, 1, 0, 0, "mem: error debug attach rc=66561\r\n"),
        (100, 0, 0, 0xFA01, 1, 0, 0, "mem: error debug attach refused rc=64001\r\n"),
        (100, 0, 0, 0xF001, 1, 0, 0, "mem: error debug attach refused rc=61441\r\n"),
        (100, 0, 0, 0xE401, 1, 0, 0, "mem: error debug attach refused rc=58369\r\n"),
        (100, 0, 0, 999, 1, 0, 0, "mem: error debug attach rc=999\r\n"),
        (100, 0, 0, 0x41001, 2, 0, 0, "mem: error target process exited rc=0\r\n"),
        (100, 0, 0, 77, 2, 0, 0, "mem: error continue debug event rc=77\r\n"),
        (100, 0, 0, 0, 0, 1, 0, "mem: error target process exited rc=0\r\n"),
        (100, 0, 0, 123, 3, 0, 0, "mem: error initialize ldr:dmnt rc=123\r\n"),
        (100, 0, 0, 124, 4, 0, 0, "mem: error get module info rc=124\r\n"),
        (100, 0, 0, 125, 5, 0, 0, "mem: error get heap base rc=125\r\n"),
    ] {
        unsafe {
            host_mem_reset();
            host_process_reset(process_fail);
            host_mem_set_app(app_pid, 0x0100123400000000, app_rc, app_stage);
            host_mem_set_attach_fault(attach_rc, attach_stage);
            host_mem_set_attach_exit(attach_exit);
        }
        mem::test_reset();
        protocol::test_receive("mem attach");
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, expected);
        // Every failed attach leaves the debug handle closed.
        assert_eq!(unsafe { host_mem_stat(3) }, 0, "{expected}");
        protocol::test_receive("mem");
        protocol::test_run_one();
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(line, "mem: detached\r\n", "{expected}");
    }
    unsafe { host_process_reset(0) };
    protocol::test_session(-1);
}

#[test]
fn mem_game_switch_and_process_exit_detection() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_process_reset(0);
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // A new foreground PID detaches the old handle before attaching the new one.
    unsafe { host_mem_set_app(200, 0x0100123400000001, 0, 0) };
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=200 title=0100123400000001 main=0x800000 heap=0x60000000\r\n"
    );
    assert_eq!(unsafe { host_mem_stat(0) }, 2);
    assert_eq!(unsafe { host_mem_stat(1) }, 1);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    // Target exit: the pump (or the poll inside the next command) drains the
    // ExitProcess event; the pump owns the handle close.
    unsafe { host_mem_trigger_exit(1) };
    protocol::test_receive("mem read main+0x0 16");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: error target process exited rc=0\r\n");
    assert_eq!(unsafe { host_mem_stat(2) }, 0);
    assert!(wait_for(2000, || unsafe { host_mem_stat(3) } == 0));
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: detached\r\n");
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    protocol::test_session(-1);
}

#[test]
fn mem_watchdog_auto_detaches_on_exit_and_ignores_stale_gen() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // A contended C lock makes the non-blocking watchdog tick a no-op.
    unsafe { host_mem_set_try_busy(1) };
    mem::watchdog_tick();
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: attached pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // A clean tick observes ExitProcess and clears state of the matching generation.
    let marker = "mem: auto-detached; target process exited";
    let count = || {
        let mut n = 0usize;
        log::dump(1000, |s| n += (s == marker.as_bytes()) as usize);
        n
    };
    let before = count();
    unsafe {
        host_mem_set_try_busy(0);
        host_mem_trigger_exit(1);
    }
    // The try-lock tick may lose the race to the pump draining the event;
    // retry until the pump has closed the handle. Exactly one clear fires.
    for _ in 0..2000 {
        mem::watchdog_tick();
        if unsafe { host_mem_stat(3) } == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    assert_eq!(count(), before + 1);
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: detached\r\n");
    // A generation-checked clear never fires without matching attached state:
    // the guard leaves a stale notification (no attached generation) ignored.
    unsafe { host_mem_trigger_exit(1) };
    mem::watchdog_tick();
    assert_eq!(count(), before + 1);
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: detached\r\n");
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_map_classification_filtering_and_truncation() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    unsafe { host_mem_reset() };
    mem::test_reset();
    unsafe {
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x100000, 3, 5);
        host_mem_add_region(0x900000, 0x80000, 0x14, 1);
        host_mem_add_region(0x980000, 0x80000, 4, 3);
        host_mem_add_region(0x5000000, 0x1000, 0x10, 0);
        host_mem_add_region(0x5001000, 0x1000, 0, 0);
        host_mem_add_region(0x5002000, 0x1000, 1, 1);
        host_mem_add_region(0x5003000, 0x1000, 2, 0);
        host_mem_add_region(0x60000000, 0x100000, 5, 3);
        host_mem_add_region(0x71000000, 0x10000, 0x0B, 1);
        host_mem_add_region(0x80000000, 0x100000, 0x0D, 3);
        host_mem_add_region(0x90000000, 0x1000, 6, 7);
    }
    let attach = |client: &mut BufReader<UnixStream>| {
        protocol::test_receive("mem attach");
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(
            line,
            "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
        );
    };
    let read_map = |client: &mut BufReader<UnixStream>| -> Vec<String> {
        protocol::test_receive("mem map");
        // The 262-line map exceeds the socketpair buffer: drain concurrently.
        let worker = std::thread::spawn(protocol::test_run_one);
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            let done = line == "mem: end\r\n" || line.starts_with("mem: error ");
            lines.push(line);
            if done {
                break;
            }
        }
        worker.join().unwrap();
        lines
    };
    // Unmapped, Reserved, Io and Perm_None guard pages are skipped; the four
    // anchors classify their regions and the scan ends cleanly on InvalidAddress.
    attach(&mut client);
    let lines = read_map(&mut client);
    let expected = [
        "mem: base main 0x0000000000800000 0x200000",
        "mem: base heap 0x0000000060000000 0x1000000",
        "mem: base alias 0x0000000080000000 0x100000",
        "mem: base aslr 0x0000000071000000 0x1000000",
        "mem: region main 0x0000000000800000 0x100000 r-x type=0x03",
        "mem: region main 0x0000000000900000 0x80000 r-- type=0x14",
        "mem: region main 0x0000000000980000 0x80000 rw- type=0x04",
        "mem: region heap 0x0000000060000000 0x100000 rw- type=0x05",
        "mem: region aslr 0x0000000071000000 0x10000 r-- type=0x0b",
        "mem: region alias 0x0000000080000000 0x100000 rw- type=0x0d",
        "mem: region abs 0x0000000090000000 0x1000 rwx type=0x06",
        "mem: end",
    ];
    assert_eq!(lines.len(), expected.len());
    for (got, want) in lines.iter().zip(expected) {
        assert_eq!(got, &std::format!("{want}\r\n"));
    }
    // More than 256 readable regions: exactly 256 lines, then the truncation notice.
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x60000000, 0x1000, 5, 3);
        for i in 0..300u64 {
            host_mem_add_region(0x60001000 + i * 0x1000, 0x1000, 5, 3);
        }
    }
    mem::test_reset();
    attach(&mut client);
    let lines = read_map(&mut client);
    assert_eq!(lines.len(), 262);
    assert!(lines[4..260].iter().all(|l| l.starts_with("mem: region ")));
    assert_eq!(lines[260], "mem: truncated limit=256\r\n");
    assert_eq!(lines[261], "mem: end\r\n");
    // An unexpected query error aborts; InvalidAddress at address zero is an error,
    // while InvalidAddress past zero is the clean end-of-scan stop covered above.
    for (rc, expected) in [
        (77u32, "mem: error query memory rc=77\r\n"),
        (0xCC01u32, "mem: error query memory rc=52225\r\n"),
    ] {
        unsafe {
            host_mem_reset();
            host_mem_set_app(100, 0x0100123400000000, 0, 0);
            host_mem_set_bases(
                0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
                0x1000000,
            );
            host_mem_add_region(0x800000, 0x1000, 3, 5);
            host_mem_set_query_fault(rc, 0);
        }
        mem::test_reset();
        attach(&mut client);
        let lines = read_map(&mut client);
        assert_eq!(lines.len(), 5, "rc={rc}");
        assert!(lines[0].starts_with("mem: base main"));
        assert_eq!(lines[4], expected, "rc={rc}");
    }
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_read_framing_md5_spanning_and_limits() {
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x100000, 3, 5);
        host_mem_add_region(0x900000, 0x100000, 0x14, 1);
        host_mem_add_region(0x60000000, 0x400000, 5, 3);
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut reader = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // Small reads through every spec form: exact bytes, MD5 and frame terminators.
    for (spec, base) in [
        ("main+0x10", 0x800010u64),
        ("heap+0x0", 0x60000000u64),
        ("abs:0X00800000", 0x800000u64),
    ] {
        protocol::test_receive(&std::format!("mem read {spec} 32"));
        protocol::test_run_one();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "mem: begin 32\r\n", "{spec}");
        let mut bytes = [0u8; 32];
        reader.read_exact(&mut bytes).unwrap();
        for (i, b) in bytes.iter().enumerate() {
            assert_eq!(*b, ((base + i as u64) & 0xff) as u8, "{spec} byte {i}");
        }
        let mut hash = md5::Md5::new();
        hash.update(&bytes);
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            line,
            std::format!("mem: md5 {}\r\n", hash.finish().str()),
            "{spec}"
        );
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "mem: end\r\n", "{spec}");
    }
    // A read spanning adjacent readable segments with differing permissions.
    let len = 0x180000;
    protocol::test_receive(&std::format!("mem read main+0x0 {len}"));
    let worker = std::thread::spawn(protocol::test_run_one);
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, std::format!("mem: begin {len}\r\n"));
    let mut bytes = vec![0u8; len];
    reader.read_exact(&mut bytes).unwrap();
    for (i, b) in bytes.iter().enumerate() {
        assert_eq!(*b, ((0x800000u64 + i as u64) & 0xff) as u8, "span byte {i}");
    }
    let mut hash = md5::Md5::new();
    hash.update(&bytes);
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, std::format!("mem: md5 {}\r\n", hash.finish().str()));
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: end\r\n");
    worker.join().unwrap();
    // The full 4 MiB cap streams on a concurrent reader thread.
    let before = unsafe { host_mem_stat(2) };
    protocol::test_receive("mem read heap+0x0 4194304");
    let worker = std::thread::spawn(protocol::test_run_one);
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: begin 4194304\r\n");
    let mut bytes = vec![0u8; 4194304];
    reader.read_exact(&mut bytes).unwrap();
    for (i, b) in bytes.iter().enumerate() {
        assert_eq!(*b, ((0x60000000u64 + i as u64) & 0xff) as u8, "4 MiB byte {i}");
    }
    let mut hash = md5::Md5::new();
    hash.update(&bytes);
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, std::format!("mem: md5 {}\r\n", hash.finish().str()));
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: end\r\n");
    worker.join().unwrap();
    assert_eq!(unsafe { host_mem_stat(2) }, before + 16); // 16 x 256 KiB chunks
    // An over-cap length is rejected before attach state, query or read.
    protocol::test_receive("mem read heap+0x0 4194305");
    protocol::test_run_one();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: error length exceeds limit 4194304 rc=0\r\n");
    assert_eq!(unsafe { host_mem_stat(2) }, before + 16);
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_read_unmapped_toctou_and_error_paths() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    let run = |client: &mut BufReader<UnixStream>, command: &str| -> String {
        protocol::test_receive(command);
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        line
    };
    // Detached read.
    unsafe { host_mem_reset() };
    mem::test_reset();
    assert_eq!(
        run(&mut client, "mem read main+0x0 16"),
        "mem: error not attached rc=0\r\n"
    );
    // Bad usage and argument forms.
    for (command, expected) in [
        ("mem read", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem read main+0x0", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem read main+0x0 4 x", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem foo", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem attach x", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem detach x", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem map x", "mem: error usage: mem [attach|detach|map|read <spec> <len>] rc=0\r\n"),
        ("mem read bogus 16", "mem: error invalid address spec rc=0\r\n"),
        ("mem read main+0x0 0", "mem: error invalid length rc=0\r\n"),
        ("mem read main+0x0 x", "mem: error invalid length rc=0\r\n"),
    ] {
        assert_eq!(run(&mut client, command), expected, "{command}");
    }
    // A Perm_None guard page inside the range rejects the whole read.
    for regions in [
        [(0x800000u64, 0x1000u64, 3u32, 5u32), (0x801000, 0x1000, 4, 0)],
        [(0x800000, 0x1000, 3, 5), (0x802000, 0x1000, 3, 5)],
    ] {
        unsafe {
            host_mem_reset();
            host_mem_set_app(100, 0x0100123400000000, 0, 0);
            host_mem_set_bases(
                0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
                0x1000000,
            );
            for (addr, size, kind, perm) in regions {
                host_mem_add_region(addr, size, kind, perm);
            }
        }
        mem::test_reset();
        assert_eq!(
            run(&mut client, "mem attach"),
            "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
        );
        assert_eq!(
            run(&mut client, "mem read main+0x0 8192"),
            "mem: error unmapped or unreadable rc=0\r\n"
        );
        assert_eq!(unsafe { host_mem_stat(2) }, 0);
        // u64 overflow on the spec offset and on addr + len.
        assert_eq!(
            run(&mut client, "mem read abs:0xffffffffffffffff 16"),
            "mem: error address overflow rc=0\r\n"
        );
        assert_eq!(
            run(&mut client, "mem read main+0xffffffffffffffff 1"),
            "mem: error address overflow rc=0\r\n"
        );
        assert_eq!(unsafe { host_mem_stat(2) }, 0);
    }
    // TOCTOU: svcReadDebugProcessMemory fails after the query walk passed.
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x80000, 3, 5);
        host_mem_set_read_fault(77, 1);
    }
    mem::test_reset();
    assert_eq!(
        run(&mut client, "mem attach"),
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // The first reply byte is the error: zero "mem: begin" was sent.
    assert_eq!(
        run(&mut client, "mem read main+0x0 524288"),
        "mem: error read memory rc=77\r\n"
    );
    assert_eq!(unsafe { host_mem_stat(2) }, 2);
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_lifecycle_cleanup_on_quit_kill_and_reboot() {
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    unsafe extern "C" {
        fn host_reboot_reset();
        fn host_reboot_stat(n: i32) -> i32;
    }
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_process_reset(0);
        host_reboot_reset();
        host_mem_set_app(123, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    let attached = |client: &mut BufReader<UnixStream>| {
        protocol::test_receive("mem attach");
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(
            line,
            "mem: ok pid=123 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
        );
    };
    // kill <pid> detaches the attached PID before sa_terminate.
    attached(&mut client);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    protocol::test_receive("kill 123");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "kill: ok 123\r\n");
    assert_eq!(unsafe { host_process_stat(0) }, 123);
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    // quit <title-id> of the attached PID detaches before sa_terminate.
    attached(&mut client);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    unsafe { host_process_reset(0) };
    protocol::test_receive("quit 0100123400000000");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "quit: ok 123\r\n");
    assert_eq!(unsafe { host_process_stat(0) }, 123);
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    // reboot detaches before the bpc request.
    attached(&mut client);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    protocol::test_receive("reboot");
    let worker = std::thread::spawn(protocol::test_run_one);
    let mut receipt = String::new();
    client.read_to_string(&mut receipt).unwrap();
    assert_eq!(receipt, "reboot: ok\r\n");
    worker.join().unwrap();
    assert_eq!(unsafe { host_reboot_stat(0) }, 1);
    assert_eq!(unsafe { host_mem_stat(4) }, 0); // handle closed when bpc was called
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    // Bare quit closes only the client; the debug handle survives.
    let (server2, client2) = UnixStream::pair().unwrap();
    client2
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server2.as_raw_fd());
    let mut client2 = BufReader::new(client2);
    attached(&mut client2);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    protocol::test_receive("quit");
    line.clear();
    client2.read_line(&mut line).unwrap();
    assert_eq!(line, "quit: ok\r\n");
    line.clear();
    assert_eq!(client2.read_line(&mut line).unwrap(), 0);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_attach_drains_debugger_attached_burst_and_continues() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_threads(4);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    let ok = "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n";
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, ok);
    // The mandatory attach burst (CreateProcess + CreateThread x 4 +
    // Exception(DebuggerAttached, Stopped)) is drained in full and continued
    // with ExceptionHandled|ContinueAll (0x5); the target keeps running.
    assert_eq!(unsafe { host_mem_stat(7) }, 6);
    assert_eq!(unsafe { host_mem_stat(5) }, 1);
    assert_eq!(unsafe { host_mem_stat(8) }, 5);
    assert_eq!(unsafe { host_mem_stat(6) }, 0);
    assert_eq!(unsafe { host_mem_stat(3) }, 1);
    assert_eq!(unsafe { host_mem_stat(9) }, 1); // the event pump is live
    // Idempotent re-attach neither re-attaches nor continues again.
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, ok);
    assert_eq!(unsafe { host_mem_stat(0) }, 1);
    assert_eq!(unsafe { host_mem_stat(5) }, 1);
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    // svcCancelSynchronization + join retire the pump thread.
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 1));
    assert_eq!(unsafe { host_mem_stat(3) }, 0);
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_attach_80_thread_process_drains_fully() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_threads(80);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // 82 initial events (1 + 80 + 1) exceed the old 64-event cap; leaving any
    // queued would make svcContinueDebugEvent fail with ResultBusy.
    assert_eq!(unsafe { host_mem_stat(7) }, 82);
    assert_eq!(unsafe { host_mem_stat(5) }, 1);
    assert_eq!(unsafe { host_mem_stat(6) }, 0);
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 1));
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_late_thread_events_are_continued_not_exit() {
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x100000, 3, 5);
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // Each stopped CreateThread / ExitThread / Exception event suspends the
    // target; the pump drains and continues it instead of reporting exit.
    for (kind, exc, drained, continues) in [
        (1u32, 0u32, 7u32, 2u32), // CreateThread, Stopped
        (3, 0, 8, 3),             // ExitThread, Stopped
        (4, 7, 9, 4),             // Exception(DebuggerBreak), Stopped
    ] {
        unsafe { host_mem_queue_event(kind, 1, exc) };
        assert!(
            wait_for(2000, || unsafe {
                host_mem_stat(6) == 0
                    && host_mem_stat(7) == drained
                    && host_mem_stat(5) == continues
            }),
            "kind={kind}"
        );
        protocol::test_receive("mem");
        protocol::test_run_one();
        line.clear();
        client.read_line(&mut line).unwrap();
        assert_eq!(
            line,
            "mem: attached pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n",
            "kind={kind}"
        );
    }
    // Still attached: a full binary read round-trips.
    protocol::test_receive("mem read main+0x0 16");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: begin 16\r\n");
    let mut bytes = [0u8; 16];
    client.read_exact(&mut bytes).unwrap();
    for (i, b) in bytes.iter().enumerate() {
        assert_eq!(*b, ((0x800000u64 + i as u64) & 0xff) as u8, "byte {i}");
    }
    let mut hash = md5::Md5::new();
    hash.update(&bytes);
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, std::format!("mem: md5 {}\r\n", hash.finish().str()));
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: end\r\n");
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 1));
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_busy_race_retries_drain_and_continue() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_busy_race(1);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    // The attach continue returned ResultBusy with one racing CreateThread;
    // the retry drained it and the second continue succeeded.
    assert_eq!(unsafe { host_mem_stat(7) }, 7);
    assert_eq!(unsafe { host_mem_stat(5) }, 1);
    assert_eq!(unsafe { host_mem_stat(6) }, 0);
    // Two consecutive races inside the pump's own continue loop.
    unsafe {
        host_mem_set_busy_race(2);
        host_mem_queue_event(1, 1, 0);
    }
    assert!(wait_for(2000, || unsafe { host_mem_stat(6) } == 0));
    assert_eq!(unsafe { host_mem_stat(7) }, 10); // 6 + 1 queued + 2 injected
    assert_eq!(unsafe { host_mem_stat(5) }, 2);
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 1));
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_query_read_process_terminated_auto_detaches() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    let attach = |client: &mut BufReader<UnixStream>| {
        protocol::test_receive("mem attach");
        protocol::test_run_one();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(
            line,
            "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
        );
    };
    // svcQueryDebugProcessMemory returns ResultProcessTerminated.
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x100000, 3, 5);
        host_mem_set_query_fault(0x41001, 0);
    }
    mem::test_reset();
    attach(&mut client);
    protocol::test_receive("mem map");
    protocol::test_run_one();
    let mut line = String::new();
    for _ in 0..4 {
        client.read_line(&mut line).unwrap();
    }
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: error target process exited rc=0\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(3) } == 0));
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: detached\r\n");
    // svcReadDebugProcessMemory returns ResultProcessTerminated after the
    // query walk already passed: same mapping, zero payload bytes.
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
        host_mem_add_region(0x800000, 0x100000, 3, 5);
        host_mem_set_read_fault(0x41001, 0);
    }
    mem::test_reset();
    attach(&mut client);
    protocol::test_receive("mem read main+0x0 16");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: error target process exited rc=0\r\n");
    assert_eq!(unsafe { host_mem_stat(2) }, 1);
    assert!(wait_for(2000, || unsafe { host_mem_stat(3) } == 0));
    protocol::test_receive("mem");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: detached\r\n");
    mem::test_reset();
    protocol::test_session(-1);
}

#[test]
fn mem_event_pump_lifecycle_and_teardown() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{io::AsRawFd, net::UnixStream},
    };
    let _guard = SERIAL.lock().unwrap();
    setup();
    unsafe {
        host_mem_reset();
        host_mem_set_app(100, 0x0100123400000000, 0, 0);
        host_mem_set_bases(
            0x800000, 0x200000, 0x60000000, 0x1000000, 0x80000000, 0x100000, 0x71000000,
            0x1000000,
        );
    }
    mem::test_reset();
    let (server, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    protocol::test_session(server.as_raw_fd());
    let mut client = BufReader::new(client);
    // Attach spawns exactly one pump thread.
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    assert_eq!(unsafe { host_mem_stat(9) }, 1);
    // With no Rust command in flight, the pump's fake wait/wake drains the
    // event and continues it autonomously.
    unsafe { host_mem_queue_event(1, 1, 0) };
    assert!(wait_for(2000, || unsafe {
        host_mem_stat(7) == 7 && host_mem_stat(6) == 0 && host_mem_stat(5) == 2
    }));
    // Detach: svcCancelSynchronization wakes the pump, then it is joined.
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 1));
    // Re-attach starts a fresh pump; a second teardown retires it.
    protocol::test_receive("mem attach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(
        line,
        "mem: ok pid=100 title=0100123400000000 main=0x800000 heap=0x60000000\r\n"
    );
    assert_eq!(unsafe { host_mem_stat(9) }, 2);
    assert_eq!(unsafe { host_mem_stat(10) }, 1);
    protocol::test_receive("mem detach");
    protocol::test_run_one();
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "mem: ok detached\r\n");
    assert!(wait_for(2000, || unsafe { host_mem_stat(10) } == 2));
    mem::test_reset();
    protocol::test_session(-1);
}
