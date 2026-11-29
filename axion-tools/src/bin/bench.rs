//! Dependency-free benchmark and regression tracker for Axion.
//!
//! The tool runs two deterministic, loopback-only scenarios:
//!
//! * `status-ping`: a TCP listener bound to `127.0.0.1:0` answers real 26.3
//!   handshake/status/ping frames, and the tool measures request/round-trip
//!   latency with `Instant`.
//! * `client-workload`: an in-process N-client harness built from the same
//!   wire helpers as `smoke_test` performs login, chat and movement framing.
//!   Each synthetic tick is timed with `Instant`; p50/p99/max are reported.
//!
//! The client workload deliberately exercises the protocol codec and the
//! broadcast-shaped hot paths rather than the full `axion-server` process:
//! per-tick server instrumentation is outside this binary's ownership. See
//! TODO section 11 for the limitation.
//!
//! Results are written to `bench/results/` as `baseline.json`/`baseline.txt`
//! or `latest.json`/`latest.txt`, including rustc version, commit hash and
//! host metadata. `--mode check` fails when the baseline p99 tick time grows
//! by more than 10%.

use std::alloc::{GlobalAlloc, Layout, System};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write as IoWrite};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axion_protocol::packets::{
    login, parse_chat_message, parse_handshake, parse_login_start, parse_position, play, status,
};
use axion_protocol::{
    frame_packet, frame_packet_compressed, offline_uuid, pseudo_uuid_v4, Cursor, FrameDecoder,
    Writer, MAX_FRAME_LEN, PROTOCOL_VERSION,
};

const COMPRESSION_THRESHOLD: i32 = 256;
const SCHEMA_VERSION: u32 = 1;
const MAX_CLIENTS: usize = 32;
const MAX_TICKS: usize = 2_000;
const MAX_PINGS: usize = 512;
const MAX_RUNS: usize = 5;
const MAX_CHAT_PER_CLIENT: usize = 8;
const MAX_MOVEMENT_PER_CLIENT: usize = 8;
const P99_REGRESSION_LIMIT_PERCENT: u64 = 10;

// ---------------------------------------------------------------------------
// Bench-only counting allocator.
// ---------------------------------------------------------------------------

/// Counts allocations made by this benchmark process only. It is never linked
/// into the server; counting is switched on around measured sections so setup
/// and reporting are separated from the workload.
struct BenchAllocator;

static COUNT_ALLOCATIONS: AtomicBool = AtomicBool::new(false);
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static DEALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for BenchAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            DEALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() && COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            let old = layout.size() as u64;
            let new = new_size as u64;
            if new >= old {
                ALLOC_BYTES.fetch_add(new - old, Ordering::Relaxed);
            } else {
                ALLOC_BYTES.fetch_sub(old - new, Ordering::Relaxed);
            }
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: BenchAllocator = BenchAllocator;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AllocSnapshot {
    allocs: u64,
    reallocs: u64,
    deallocs: u64,
    live_bytes: u64,
}

fn allocation_snapshot() -> AllocSnapshot {
    AllocSnapshot {
        allocs: ALLOC_CALLS.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
        deallocs: DEALLOC_CALLS.load(Ordering::Relaxed),
        live_bytes: ALLOC_BYTES.load(Ordering::Relaxed),
    }
}

fn allocation_delta(before: AllocSnapshot, after: AllocSnapshot) -> AllocSnapshot {
    AllocSnapshot {
        allocs: after.allocs.saturating_sub(before.allocs),
        reallocs: after.reallocs.saturating_sub(before.reallocs),
        deallocs: after.deallocs.saturating_sub(before.deallocs),
        live_bytes: after.live_bytes.wrapping_sub(before.live_bytes),
    }
}

fn with_allocation_counting<T>(work: impl FnOnce() -> T) -> (T, AllocSnapshot) {
    let before = allocation_snapshot();
    COUNT_ALLOCATIONS.store(true, Ordering::Relaxed);
    let result = work();
    COUNT_ALLOCATIONS.store(false, Ordering::Relaxed);
    let after = allocation_snapshot();
    (result, allocation_delta(before, after))
}

// ---------------------------------------------------------------------------
// CLI.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Baseline,
    Check,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Check => "check",
        }
    }
}

#[derive(Clone, Debug)]
struct Options {
    mode: Mode,
    clients: usize,
    ticks: usize,
    warmup_ticks: usize,
    pings: usize,
    chat_per_client: usize,
    movement_per_client: usize,
    runs: usize,
    results_dir: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Check,
            clients: 8,
            ticks: 240,
            warmup_ticks: 32,
            pings: 96,
            chat_per_client: 2,
            movement_per_client: 2,
            runs: 3,
            results_dir: workspace_root().join("bench").join("results"),
        }
    }
}

fn print_help() {
    println!(
        "axion-bench - reproducible Axion wire-level benchmarks\n\
         \n\
         Usage:\n\
         \x20 cargo run -p axion-tools --bin bench -- [OPTIONS]\n\
         \n\
         Options:\n\
         \x20 --mode baseline|check   Write a new baseline, or compare against bench/results/baseline.json (default: check)\n\
         \x20 --clients N             Simulated login/chat/movement clients, 1..={MAX_CLIENTS} (default: 8)\n\
         \x20 --ticks N               Measured synthetic ticks per run, 16..={MAX_TICKS} (default: 240)\n\
         \x20 --warmup-ticks N        Unmeasured ticks per run, 0..<ticks (default: 32)\n\
         \x20 --pings N               Status ping round trips, 1..={MAX_PINGS} (default: 96)\n\
         \x20 --chat-per-client N     Chat messages per client per tick, 0..={MAX_CHAT_PER_CLIENT} (default: 2)\n\
         \x20 --movement-per-client N Position packets per client per tick, 0..={MAX_MOVEMENT_PER_CLIENT} (default: 2)\n\
         \x20 --runs N                Repeated runs; p50/p99 are medians of per-run values, 1..={MAX_RUNS} (default: 3)\n\
         \x20 --results-dir PATH      Output directory (default: <workspace>/bench/results)\n\
         \x20 -h, --help              Show this help\n\
         \n\
         Output:\n\
         \x20 baseline mode writes baseline.json and baseline.txt; check mode writes latest.json and latest.txt.\n\
         \x20 Check mode exits non-zero when the p99 tick time exceeds the baseline by more than {P99_REGRESSION_LIMIT_PERCENT}%.\n\
         \n\
         Scope:\n\
         \x20 Status ping uses a loopback-only 127.0.0.1:0 listener. The client workload is an in-process\n\
         \x20 representative login/chat/movement harness using axion-protocol framing; it does not drive\n\
         \x20 the axion-server tick loop (see TODO section 11). No external network or third-party crates."
    );
}

fn parse_args() -> Result<Option<Options>, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_help();
        return Ok(None);
    }

    let mut opts = Options::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        let (key, inline) = match arg.split_once('=') {
            Some((key, value)) => (key, Some(value.to_owned())),
            None => (arg.as_str(), None),
        };
        let value = match inline {
            Some(value) => value,
            None => {
                index += 1;
                args.get(index)
                    .cloned()
                    .ok_or_else(|| format!("missing value for {key}"))?
            }
        };
        match key {
            "--mode" => {
                opts.mode = match value.as_str() {
                    "baseline" => Mode::Baseline,
                    "check" => Mode::Check,
                    other => {
                        return Err(format!("invalid --mode {other:?}; use baseline or check"))
                    }
                }
            }
            "--clients" => opts.clients = parse_usize(key, &value)?,
            "--ticks" => opts.ticks = parse_usize(key, &value)?,
            "--warmup-ticks" => opts.warmup_ticks = parse_usize(key, &value)?,
            "--pings" => opts.pings = parse_usize(key, &value)?,
            "--chat-per-client" => opts.chat_per_client = parse_usize(key, &value)?,
            "--movement-per-client" => opts.movement_per_client = parse_usize(key, &value)?,
            "--runs" => opts.runs = parse_usize(key, &value)?,
            "--results-dir" => opts.results_dir = PathBuf::from(value),
            other => return Err(format!("unknown argument {other:?}; use --help")),
        }
        index += 1;
    }

    ensure(
        (1..=MAX_CLIENTS).contains(&opts.clients),
        format!("--clients must be 1..={MAX_CLIENTS}"),
    )?;
    ensure(
        (16..=MAX_TICKS).contains(&opts.ticks),
        format!("--ticks must be 16..={MAX_TICKS}"),
    )?;
    ensure(
        opts.warmup_ticks < opts.ticks,
        "--warmup-ticks must be less than --ticks (at least one measured tick)",
    )?;
    ensure(
        (1..=MAX_PINGS).contains(&opts.pings),
        format!("--pings must be 1..={MAX_PINGS}"),
    )?;
    ensure(
        opts.chat_per_client <= MAX_CHAT_PER_CLIENT,
        format!("--chat-per-client must be 0..={MAX_CHAT_PER_CLIENT}"),
    )?;
    ensure(
        opts.movement_per_client <= MAX_MOVEMENT_PER_CLIENT,
        format!("--movement-per-client must be 0..={MAX_MOVEMENT_PER_CLIENT}"),
    )?;
    ensure(
        (1..=MAX_RUNS).contains(&opts.runs),
        format!("--runs must be 1..={MAX_RUNS}"),
    )?;
    Ok(Some(opts))
}

fn parse_usize(key: &str, value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| format!("{key} expects a non-negative integer, got {value:?}"))
}

fn ensure(condition: bool, message: impl Into<String>) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

// ---------------------------------------------------------------------------
// Status ping burst (loopback TCP).
// ---------------------------------------------------------------------------

struct StatusServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    listener_thread: Option<thread::JoinHandle<()>>,
    handler_threads: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

impl StatusServer {
    fn start() -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let handlers: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let listener_stop = Arc::clone(&stop);
        let listener_handlers = Arc::clone(&handlers);
        let listener_thread = thread::Builder::new()
            .name("axion-bench-status-listener".to_owned())
            .spawn(move || {
                while !listener_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let handler_stop = Arc::clone(&listener_stop);
                            match thread::Builder::new()
                                .name("axion-bench-status-client".to_owned())
                                .spawn(move || serve_status(stream, handler_stop))
                            {
                                Ok(handle) => {
                                    if let Ok(mut list) = listener_handlers.lock() {
                                        list.push(handle);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            addr,
            stop,
            listener_thread: Some(listener_thread),
            handler_threads: handlers,
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        let mut handlers = match self.handler_threads.lock() {
            Ok(handlers) => handlers,
            Err(poisoned) => poisoned.into_inner(),
        };
        for handle in handlers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn serve_status(mut stream: TcpStream, stop: Arc<AtomicBool>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut decoder = FrameDecoder::new(MAX_FRAME_LEN);
    let mut chunk = [0u8; 4 * 1024];
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut handshake_seen = false;

    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => decoder.push(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return,
        }
        loop {
            let frame = match decoder.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => return,
            };
            let (id, body) = frame;
            match id {
                0 if !handshake_seen => {
                    let Some((version, _, _, next_state)) = parse_handshake(&body) else {
                        return;
                    };
                    if version != PROTOCOL_VERSION || next_state != 1 {
                        return;
                    }
                    handshake_seen = true;
                }
                id if id == status::REQUEST && handshake_seen => {
                    if write_frame(
                        &mut stream,
                        status::SERVER_INFO,
                        &axion_protocol::packets::status_server_info("Axion bench", 64, 1),
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                status::PING if handshake_seen => {
                    let Ok(value) = Cursor::new(&body).read_i64() else {
                        return;
                    };
                    if write_frame(
                        &mut stream,
                        status::PONG,
                        &axion_protocol::packets::status_pong(value),
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

fn write_frame(stream: &mut TcpStream, id: u32, body: &[u8]) -> Result<(), String> {
    stream
        .write_all(&frame_packet(id, body))
        .map_err(|e| e.to_string())
}

fn read_frame(
    stream: &mut TcpStream,
    decoder: &mut FrameDecoder,
    chunk: &mut [u8],
    deadline: Instant,
) -> Result<(u32, Vec<u8>), String> {
    loop {
        if let Some(frame) = decoder.next_frame().map_err(|e| e.to_string())? {
            return Ok(frame);
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for status frame".to_owned());
        }
        match stream.read(chunk) {
            Ok(0) => return Err("status server closed the connection".to_owned()),
            Ok(count) => decoder.push(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn run_status_burst(pings: usize) -> Result<Vec<Duration>, String> {
    let server = StatusServer::start()?;
    let outcome = (|| {
        let mut stream = TcpStream::connect(server.addr).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;

        let mut hello = Writer::new();
        hello
            .write_varint(PROTOCOL_VERSION)
            .write_string("127.0.0.1")
            .write_u16(server.addr.port())
            .write_varint(1);
        let mut request = Vec::with_capacity(hello.len());
        request.extend_from_slice(&frame_packet(0, hello.as_slice()));
        request.extend_from_slice(&frame_packet(status::REQUEST, &[]));
        stream.write_all(&request).map_err(|e| e.to_string())?;

        let mut decoder = FrameDecoder::new(MAX_FRAME_LEN);
        let mut chunk = [0u8; 4 * 1024];
        let deadline = Instant::now() + Duration::from_secs(10);
        let (id, body) = read_frame(&mut stream, &mut decoder, &mut chunk, deadline)?;
        ensure(id == status::SERVER_INFO, "expected status server info")?;
        let info = Cursor::new(&body)
            .read_string()
            .map_err(|e| e.to_string())?;
        ensure(
            info.contains("\"protocol\":777") && info.contains("\"name\":\"26.3\""),
            format!("unexpected status JSON: {info}"),
        )?;

        let mut samples = Vec::with_capacity(pings);
        for ping in 0..pings {
            let value = 0x5a5a_0000u64.wrapping_add(ping as u64) as i64;
            let started = Instant::now();
            stream
                .write_all(&frame_packet(
                    status::PING,
                    &axion_protocol::packets::status_pong(value),
                ))
                .map_err(|e| e.to_string())?;
            let (reply_id, reply_body) = read_frame(
                &mut stream,
                &mut decoder,
                &mut chunk,
                started + Duration::from_secs(5),
            )?;
            ensure(reply_id == status::PONG, "expected status pong")?;
            let echoed = Cursor::new(&reply_body)
                .read_i64()
                .map_err(|e| e.to_string())?;
            ensure(echoed == value, "pong did not echo ping payload")?;
            samples.push(started.elapsed());
        }
        Ok(samples)
    })();
    server.stop();
    outcome
}

// ---------------------------------------------------------------------------
// Synthetic N-client login/chat/movement workload.
// ---------------------------------------------------------------------------

struct SimClient {
    entity_id: i32,
    name: String,
    inbox: Vec<Vec<u8>>,
}

fn decode_frame(frame: &[u8]) -> Result<(u32, Vec<u8>), String> {
    decode_frame_with_threshold(frame, -1)
}

fn decode_frame_with_threshold(frame: &[u8], threshold: i32) -> Result<(u32, Vec<u8>), String> {
    let mut envelope = Cursor::new(frame);
    let length = envelope.read_varint().map_err(|e| e.to_string())?;
    ensure(length > 0, "empty frame")?;
    ensure(
        length as usize <= MAX_FRAME_LEN,
        format!("frame length {length} exceeds {MAX_FRAME_LEN}"),
    )?;
    let data = envelope
        .read_bytes(length as usize)
        .map_err(|e| e.to_string())?;
    let payload = if threshold >= 0 {
        let mut header = Cursor::new(data);
        let uncompressed_len = header.read_varint().map_err(|e| e.to_string())?;
        ensure(uncompressed_len >= 0, "negative uncompressed frame length")?;
        if uncompressed_len == 0 {
            header.read_rest().to_vec()
        } else {
            axion_protocol::compression::decode_compressed(data, MAX_FRAME_LEN)
                .map_err(|e| e.to_string())?
        }
    } else {
        data.to_vec()
    };
    let mut packet = Cursor::new(&payload);
    let id = packet.read_varint().map_err(|e| e.to_string())? as u32;
    Ok((id, packet.read_rest().to_vec()))
}

fn handshake_body(port: u16, next_state: i32) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_varint(PROTOCOL_VERSION)
        .write_string("127.0.0.1")
        .write_u16(port)
        .write_varint(next_state);
    out.into_inner()
}

fn login_start_body(name: &str) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(name).write_bytes(&[0xaa; 16]);
    out.into_inner()
}

fn chat_body(message: &str) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(message)
        .write_i64(0)
        .write_i64(0)
        .write_bool(false)
        .write_varint(0)
        .write_bytes(&[0, 0, 0])
        .write_u8(0);
    out.into_inner()
}

fn movement_body(x: f64, y: f64, z: f64, yaw: f32, pitch: f32) -> Vec<u8> {
    let mut out = Writer::with_capacity(40);
    out.write_f64(x)
        .write_f64(y)
        .write_f64(z)
        .write_f32(yaw)
        .write_f32(pitch)
        .write_u8(0);
    out.into_inner()
}

/// Mirrors the smoke harness login sequence with in-memory framed packets.
fn build_clients(count: usize) -> Result<Vec<SimClient>, String> {
    let mut clients = Vec::with_capacity(count);
    for index in 0..count {
        let name = format!("BenchClient{index}");
        let entity_id = 1_000 + index as i32;

        let (id, body) = decode_frame(&frame_packet(0, &handshake_body(25599, 2)))?;
        ensure(id == 0, "expected handshake frame")?;
        let (version, _, port, next_state) =
            parse_handshake(&body).ok_or("could not parse benchmark handshake")?;
        ensure(version == PROTOCOL_VERSION, "handshake protocol mismatch")?;
        ensure(port == 25599 && next_state == 2, "handshake state mismatch")?;

        let (id, body) = decode_frame(&frame_packet(login::START, &login_start_body(&name)))?;
        ensure(id == login::START, "expected login start frame")?;
        let (name_from_wire, _) =
            parse_login_start(&body).ok_or("could not parse benchmark login start")?;
        ensure(name_from_wire == name, "login username mismatch")?;

        let uuid = offline_uuid(&name);
        let session = pseudo_uuid_v4(0x5eed_0000 + index as u64);
        let (id, body) = decode_frame(&frame_packet(
            login::SUCCESS,
            &axion_protocol::packets::login_success(&uuid, &name, &session),
        ))?;
        ensure(id == login::SUCCESS, "expected login success frame")?;
        let mut success = Cursor::new(&body);
        ensure(
            success.read_uuid().map_err(|e| e.to_string())? == uuid,
            "benchmark login UUID mismatch",
        )?;
        ensure(
            success.read_string().map_err(|e| e.to_string())? == name,
            "benchmark login name mismatch",
        )?;
        let properties = success.read_varint().map_err(|e| e.to_string())?;
        ensure(properties == 0, "unexpected benchmark login properties")?;

        let ack = frame_packet(login::ACKNOWLEDGED, &[]);
        let (id, _) = decode_frame(&ack)?;
        ensure(id == login::ACKNOWLEDGED, "expected login acknowledgement")?;

        let (id, _) = decode_frame(&frame_packet(axion_protocol::packets::config::FINISH, &[]))?;
        ensure(id == 3, "expected configuration finish")?;

        let login_body = axion_protocol::packets::play_login(
            entity_id,
            false,
            count as i32,
            8,
            8,
            0,
            "minecraft:overworld",
            0,
            0,
            0,
            false,
            63,
            false,
        );
        let (id, body) = decode_frame(&frame_packet(play::LOGIN, &login_body))?;
        ensure(id == play::LOGIN, "expected join game frame")?;
        ensure(
            Cursor::new(&body).read_i32().map_err(|e| e.to_string())? == entity_id,
            "join game entity id mismatch",
        )?;

        clients.push(SimClient {
            entity_id,
            name,
            inbox: Vec::new(),
        });
    }
    Ok(clients)
}

struct TickWork {
    bytes: u64,
    frames: u64,
}

fn simulate_tick(
    clients: &mut [SimClient],
    tick: usize,
    chat_per_client: usize,
    movement_per_client: usize,
) -> Result<TickWork, String> {
    let client_count = clients.len();
    let mut inbound: Vec<(usize, u32, Vec<u8>)> =
        Vec::with_capacity(client_count * (chat_per_client + movement_per_client));
    let mut work = TickWork {
        bytes: 0,
        frames: 0,
    };

    for index in 0..client_count {
        for message_index in 0..chat_per_client {
            let message = format!("bench {tick} {index} {message_index} {}", "x".repeat(32));
            let body = chat_body(&message);
            let frame = frame_packet_compressed(play::CHAT_MESSAGE, &body, COMPRESSION_THRESHOLD);
            work.bytes += frame.len() as u64;
            work.frames += 1;
            inbound.push((index, play::CHAT_MESSAGE, frame));
        }
        for move_index in 0..movement_per_client {
            let x = (index as f64) * 0.5 + (move_index as f64) * 0.125;
            let y = 64.0 + (tick % 8) as f64 * 0.0625;
            let z = -(index as f64) * 0.25;
            let yaw = ((index + move_index) % 360) as f32;
            let pitch = ((tick + move_index) % 180) as f32 - 90.0;
            let body = movement_body(x, y, z, yaw, pitch);
            let frame =
                frame_packet_compressed(play::POSITION_LOOK_IN, &body, COMPRESSION_THRESHOLD);
            work.bytes += frame.len() as u64;
            work.frames += 1;
            inbound.push((index, play::POSITION_LOOK_IN, frame));
        }
    }

    // The server decodes each inbound frame, then broadcasts body bytes once
    // and clones one frame per peer (the allocation pattern TODO P0.2 targets).
    for (sender, id, frame) in inbound {
        let (frame_id, body) = decode_frame_with_threshold(&frame, COMPRESSION_THRESHOLD)?;
        ensure(frame_id == id, "client frame id mismatch")?;
        match id {
            play::CHAT_MESSAGE => {
                let message = parse_chat_message(&body).ok_or("invalid benchmark chat body")?;
                let name = clients[sender].name.clone();
                let broadcast = frame_packet(
                    play::SYSTEM_CHAT,
                    &axion_protocol::packets::play_system_chat(
                        &format!("<{name}> {message}"),
                        false,
                    ),
                );
                for peer in 0..client_count {
                    if peer != sender {
                        clients[peer].inbox.push(broadcast.clone());
                        work.frames += 1;
                    }
                }
            }
            play::POSITION_LOOK_IN => {
                let (x, y, z, yaw, pitch) =
                    parse_position(&body, true).ok_or("invalid benchmark position body")?;
                let entity_id = clients[sender].entity_id;
                let update = frame_packet(
                    play::SYNC_ENTITY_POSITION,
                    &axion_protocol::packets::play_sync_entity_position(
                        entity_id, x, y, z, yaw, pitch, true,
                    ),
                );
                for peer in 0..client_count {
                    if peer != sender {
                        clients[peer].inbox.push(update.clone());
                        work.frames += 1;
                    }
                }
            }
            other => return Err(format!("unexpected benchmark client packet 0x{other:02x}")),
        }
    }

    if tick % 20 == 0 {
        let update = frame_packet(
            play::UPDATE_TIME,
            &axion_protocol::packets::play_update_time(tick as i64),
        );
        for client in clients.iter_mut() {
            client.inbox.push(update.clone());
            work.frames += 1;
        }
    }

    // Clients drain their inbox so one tick does not accumulate unbounded work.
    for client in clients.iter_mut() {
        for frame in client.inbox.drain(..) {
            let (id, body) = decode_frame(&frame)?;
            match id {
                play::SYSTEM_CHAT => {
                    let mut cursor = Cursor::new(&body);
                    let tag = cursor.read_u8().map_err(|e| e.to_string())?;
                    ensure(tag == 8, "expected NBT string chat")?;
                    let length = cursor.read_u16().map_err(|e| e.to_string())? as usize;
                    let _ = cursor.read_bytes(length).map_err(|e| e.to_string())?;
                }
                play::SYNC_ENTITY_POSITION => {
                    let mut cursor = Cursor::new(&body);
                    let _ = cursor.read_varint().map_err(|e| e.to_string())?;
                    let _ = cursor.read_varint().map_err(|e| e.to_string())?;
                    for _ in 0..3 {
                        let _ = cursor.read_f64().map_err(|e| e.to_string())?;
                    }
                    for _ in 0..2 {
                        let _ = cursor.read_f32().map_err(|e| e.to_string())?;
                    }
                    let _ = cursor.read_bool().map_err(|e| e.to_string())?;
                }
                play::UPDATE_TIME => {
                    let _ = Cursor::new(&body).read_i64().map_err(|e| e.to_string())?;
                }
                other => return Err(format!("unexpected benchmark server packet 0x{other:02x}")),
            }
        }
    }

    Ok(work)
}

struct WorkloadResult {
    tick_samples: Vec<Duration>,
    bytes: u64,
    frames: u64,
}

fn run_workload(opts: &Options, clients: &mut [SimClient]) -> Result<WorkloadResult, String> {
    let mut result = WorkloadResult {
        tick_samples: Vec::with_capacity(opts.ticks.saturating_sub(opts.warmup_ticks)),
        bytes: 0,
        frames: 0,
    };
    for tick in 0..opts.ticks {
        let started = Instant::now();
        let work = simulate_tick(
            clients,
            tick,
            opts.chat_per_client,
            opts.movement_per_client,
        )?;
        let elapsed = started.elapsed();
        result.bytes = result.bytes.saturating_add(work.bytes);
        result.frames = result.frames.saturating_add(work.frames);
        if tick >= opts.warmup_ticks {
            result.tick_samples.push(elapsed);
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Measurement aggregation and reporting.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    samples: usize,
    p50_ns: u64,
    p99_ns: u64,
    max_ns: u64,
}

fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u64::MAX as u128) as u64
}

fn percentile_sorted(sorted: &[u64], percent: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = (sorted.len() - 1) * percent / 100;
    sorted[index]
}

fn stats_from_samples(samples: &[Duration]) -> Stats {
    let mut sorted: Vec<u64> = samples.iter().map(|sample| nanos(*sample)).collect();
    sorted.sort_unstable();
    Stats {
        samples: sorted.len(),
        p50_ns: percentile_sorted(&sorted, 50),
        p99_ns: percentile_sorted(&sorted, 99),
        max_ns: sorted.last().copied().unwrap_or(0),
    }
}

fn median_u64(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() - 1) / 2]
}

#[derive(Clone, Copy, Debug, Default)]
struct Allocations {
    status: AllocSnapshot,
    setup: AllocSnapshot,
    tick: AllocSnapshot,
}

#[derive(Clone, Debug)]
struct Report {
    schema: u32,
    generated_at_unix_secs: u64,
    mode: Mode,
    options: Options,
    rustc_version: String,
    commit: String,
    host: String,
    os: String,
    arch: String,
    cpu_count: usize,
    kernel: String,
    page_size: u64,
    status: Stats,
    tick: Stats,
    allocations: Allocations,
    rss_bytes: Option<u64>,
    bytes_processed: u64,
    frames_processed: u64,
}

impl Report {
    fn to_json(&self) -> String {
        let mut out = String::with_capacity(4 * 1024);
        let _ = writeln!(out, "{{");
        let _ = writeln!(out, "  \"schema\": {},", self.schema);
        let _ = writeln!(
            out,
            "  \"generated_at_unix_secs\": {},",
            self.generated_at_unix_secs
        );
        let _ = writeln!(out, "  \"mode\": {},", json_string(self.mode.as_str()));
        let _ = writeln!(out, "  \"config\": {{");
        let _ = writeln!(
            out,
            "    \"clients\": {}, \"ticks\": {}, \"warmup_ticks\": {}, \"pings\": {},",
            self.options.clients, self.options.ticks, self.options.warmup_ticks, self.options.pings
        );
        let _ = writeln!(
            out,
            "    \"chat_per_client\": {}, \"movement_per_client\": {}, \"runs\": {}, \"compression_threshold\": {},",
            self.options.chat_per_client,
            self.options.movement_per_client,
            self.options.runs,
            COMPRESSION_THRESHOLD
        );
        let _ = writeln!(out, "    \"bind\": \"127.0.0.1:0\"");
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"environment\": {{");
        let _ = writeln!(
            out,
            "    \"rustc_version\": {},",
            json_string(&self.rustc_version)
        );
        let _ = writeln!(out, "    \"commit\": {},", json_string(&self.commit));
        let _ = writeln!(out, "    \"host\": {},", json_string(&self.host));
        let _ = writeln!(out, "    \"os\": {},", json_string(&self.os));
        let _ = writeln!(out, "    \"arch\": {},", json_string(&self.arch));
        let _ = writeln!(out, "    \"cpu_count\": {},", self.cpu_count);
        let _ = writeln!(out, "    \"kernel\": {},", json_string(&self.kernel));
        let _ = writeln!(out, "    \"page_size\": {}", self.page_size);
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"status_ping\": {{");
        let _ = writeln!(
            out,
            "    \"samples\": {}, \"p50_ns\": {}, \"p99_ns\": {}, \"max_ns\": {}",
            self.status.samples, self.status.p50_ns, self.status.p99_ns, self.status.max_ns
        );
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"tick\": {{");
        let _ = writeln!(
            out,
            "    \"samples\": {}, \"p50_ns\": {}, \"p99_ns\": {}, \"max_ns\": {},",
            self.tick.samples, self.tick.p50_ns, self.tick.p99_ns, self.tick.max_ns
        );
        let _ = writeln!(
            out,
            "    \"aggregation\": \"median of per-run percentiles\", \"max_of_runs_ns\": {}",
            self.tick.max_ns
        );
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"allocations\": {{");
        let allocation_entries = [
            ("status", self.allocations.status),
            ("setup", self.allocations.setup),
            ("tick", self.allocations.tick),
        ];
        for (index, (name, snapshot)) in allocation_entries.iter().enumerate() {
            let comma = if index + 1 == allocation_entries.len() {
                ""
            } else {
                ","
            };
            let _ = writeln!(
                out,
                "    \"{}\": {{\"allocs\": {}, \"reallocs\": {}, \"deallocs\": {}, \"live_bytes\": {}}}{}",
                name,
                snapshot.allocs,
                snapshot.reallocs,
                snapshot.deallocs,
                snapshot.live_bytes,
                comma
            );
        }
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"rss_bytes\": {},", json_option(self.rss_bytes));
        let _ = writeln!(out, "  \"bytes_processed\": {},", self.bytes_processed);
        let _ = writeln!(out, "  \"frames_processed\": {},", self.frames_processed);
        let _ = writeln!(
            out,
            "  \"scope\": {}",
            json_string(
                "loopback status TCP plus in-process synthetic client workload; not the axion-server tick loop"
            )
        );
        let _ = writeln!(out, "}}");
        out
    }

    fn to_text(&self, baseline_p99_ns: Option<u64>) -> String {
        let mut out = String::with_capacity(2 * 1024);
        let _ = writeln!(out, "axion-bench {}", self.mode.as_str());
        let _ = writeln!(out, "schema: {}", self.schema);
        let _ = writeln!(
            out,
            "commit: {}  rustc: {}",
            self.commit, self.rustc_version
        );
        let _ = writeln!(
            out,
            "host: {} ({} {}, {} CPUs, kernel {})",
            self.host, self.os, self.arch, self.cpu_count, self.kernel
        );
        let _ = writeln!(
            out,
            "config: clients={} ticks={} warmup={} pings={} chat/client={} move/client={} runs={}",
            self.options.clients,
            self.options.ticks,
            self.options.warmup_ticks,
            self.options.pings,
            self.options.chat_per_client,
            self.options.movement_per_client,
            self.options.runs
        );
        let _ = writeln!(
            out,
            "status-ping RTT ns: p50={} p99={} max={} samples={}",
            self.status.p50_ns, self.status.p99_ns, self.status.max_ns, self.status.samples
        );
        let _ = writeln!(
            out,
            "tick ns (median of per-run percentiles): p50={} p99={} max={} samples={}",
            self.tick.p50_ns, self.tick.p99_ns, self.tick.max_ns, self.tick.samples
        );
        match baseline_p99_ns {
            Some(baseline) => {
                let allowed = allowed_p99(baseline);
                let verdict = if self.tick.p99_ns <= allowed {
                    "PASS"
                } else {
                    "FAIL"
                };
                let _ = writeln!(
                    out,
                    "baseline p99={} ns, allowed<= {} ns (+{}%), current={} ns: {}",
                    baseline, allowed, P99_REGRESSION_LIMIT_PERCENT, self.tick.p99_ns, verdict
                );
            }
            None => {
                let _ = writeln!(out, "baseline p99: n/a (baseline run)");
            }
        }
        let _ = writeln!(
            out,
            "allocations (status/setup/tick): {}/{}/{} calls, {} bytes live in tick section",
            self.allocations.status.allocs,
            self.allocations.setup.allocs,
            self.allocations.tick.allocs,
            self.allocations.tick.live_bytes
        );
        let _ = writeln!(
            out,
            "rss: {}  bytes_processed={} frames_processed={}",
            self.rss_bytes
                .map(|bytes| format!("{bytes} bytes"))
                .unwrap_or_else(|| "unavailable".to_owned()),
            self.bytes_processed,
            self.frames_processed
        );
        let _ = writeln!(
            out,
            "scope: loopback status TCP plus in-process synthetic client workload; not the axion-server tick loop"
        );
        out
    }
}

fn allowed_p99(baseline_ns: u64) -> u64 {
    baseline_ns
        .saturating_mul(100 + P99_REGRESSION_LIMIT_PERCENT)
        .saturating_add(99)
        / 100
}

fn json_option(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "null".to_owned(),
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn parse_baseline_p99(json: &str) -> Result<u64, String> {
    let tick_key = json
        .find("\"tick\"")
        .ok_or("baseline has no tick section")?;
    let after_tick = &json[tick_key..];
    let p99_key = after_tick
        .find("\"p99_ns\"")
        .ok_or("baseline tick section has no p99_ns")?;
    let after_p99 = &after_tick[p99_key + "\"p99_ns\"".len()..];
    let colon = after_p99.find(':').ok_or("invalid baseline p99_ns field")?;
    let digits: String = after_p99[colon + 1..]
        .chars()
        .skip_while(|ch| ch.is_ascii_whitespace())
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits
        .parse::<u64>()
        .map_err(|_| format!("invalid baseline p99_ns value {digits:?}"))
}

// ---------------------------------------------------------------------------
// Host metadata.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn sysconf(name: i32) -> i64;
}

fn page_size() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // _SC_PAGESIZE is 30 on Linux (glibc and musl).
        let value = unsafe { sysconf(30) };
        if value > 0 {
            return value as u64;
        }
    }
    4_096
}

fn rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        resident_pages.checked_mul(page_size())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn rustc_version() -> String {
    if let Ok(version) = env::var("AXION_RUSTC_VERSION") {
        return version;
    }
    match Command::new("rustc").arg("--version").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => "unknown (rustc not available)".to_owned(),
    }
}

fn commit_hash(root: &Path) -> String {
    if let Ok(commit) = env::var("AXION_COMMIT") {
        return commit;
    }
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
    {
        if output.status.success() {
            let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !commit.is_empty() {
                return commit;
            }
        }
    }
    let head_path = root.join(".git").join("HEAD");
    if let Ok(head) = fs::read_to_string(head_path) {
        let trimmed = head.trim();
        if let Some(reference) = trimmed.strip_prefix("ref: ") {
            let path = root.join(".git").join(reference);
            if let Ok(commit) = fs::read_to_string(path) {
                let commit = commit.trim().to_owned();
                if !commit.is_empty() {
                    return commit;
                }
            }
        } else if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown".to_owned()
}

fn hostname() -> String {
    if let Ok(name) = env::var("HOSTNAME") {
        if !name.is_empty() {
            return name;
        }
    }
    fs::read_to_string("/etc/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn kernel_version() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned())
}

// ---------------------------------------------------------------------------
// Orchestration.
// ---------------------------------------------------------------------------

fn collect_report(opts: &Options) -> Result<Report, String> {
    let root = workspace_root();
    let mut status_runs = Vec::with_capacity(opts.runs);
    let mut tick_runs = Vec::with_capacity(opts.runs);
    let mut allocations = Allocations::default();
    let mut rss = None;
    let mut bytes_processed = 0u64;
    let mut frames_processed = 0u64;

    for _ in 0..opts.runs {
        let (status_result, status_allocs) =
            with_allocation_counting(|| run_status_burst(opts.pings));
        let status_samples = status_result?;
        allocations.status = sum_snapshot(allocations.status, status_allocs);

        let (clients_result, setup_allocs) =
            with_allocation_counting(|| build_clients(opts.clients));
        let mut clients = clients_result?;
        allocations.setup = sum_snapshot(allocations.setup, setup_allocs);

        let (workload_result, tick_allocs) =
            with_allocation_counting(|| run_workload(opts, &mut clients));
        let workload = workload_result?;
        allocations.tick = sum_snapshot(allocations.tick, tick_allocs);

        status_runs.push(stats_from_samples(&status_samples));
        tick_runs.push(stats_from_samples(&workload.tick_samples));
        bytes_processed = bytes_processed.saturating_add(workload.bytes);
        frames_processed = frames_processed.saturating_add(workload.frames);
        rss = rss.or_else(rss_bytes);
    }

    Ok(Report {
        schema: SCHEMA_VERSION,
        generated_at_unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        mode: opts.mode,
        options: opts.clone(),
        rustc_version: rustc_version(),
        commit: commit_hash(&root),
        host: hostname(),
        os: env::consts::OS.to_owned(),
        arch: env::consts::ARCH.to_owned(),
        cpu_count: thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1),
        kernel: kernel_version(),
        page_size: page_size(),
        status: Stats {
            samples: status_runs.iter().map(|run| run.samples).sum(),
            p50_ns: median_u64(&status_runs.iter().map(|run| run.p50_ns).collect::<Vec<_>>()),
            p99_ns: median_u64(&status_runs.iter().map(|run| run.p99_ns).collect::<Vec<_>>()),
            max_ns: status_runs.iter().map(|run| run.max_ns).max().unwrap_or(0),
        },
        tick: Stats {
            samples: tick_runs.iter().map(|run| run.samples).sum(),
            p50_ns: median_u64(&tick_runs.iter().map(|run| run.p50_ns).collect::<Vec<_>>()),
            p99_ns: median_u64(&tick_runs.iter().map(|run| run.p99_ns).collect::<Vec<_>>()),
            max_ns: tick_runs.iter().map(|run| run.max_ns).max().unwrap_or(0),
        },
        allocations,
        rss_bytes: rss,
        bytes_processed,
        frames_processed,
    })
}

fn sum_snapshot(left: AllocSnapshot, right: AllocSnapshot) -> AllocSnapshot {
    AllocSnapshot {
        allocs: left.allocs.saturating_add(right.allocs),
        reallocs: left.reallocs.saturating_add(right.reallocs),
        deallocs: left.deallocs.saturating_add(right.deallocs),
        live_bytes: left.live_bytes.wrapping_add(right.live_bytes),
    }
}

fn write_report(
    opts: &Options,
    report: &Report,
    baseline_p99_ns: Option<u64>,
) -> Result<(), String> {
    fs::create_dir_all(&opts.results_dir).map_err(|e| e.to_string())?;
    let prefix = match opts.mode {
        Mode::Baseline => "baseline",
        Mode::Check => "latest",
    };
    let json_path = opts.results_dir.join(format!("{prefix}.json"));
    let text_path = opts.results_dir.join(format!("{prefix}.txt"));
    fs::write(&json_path, report.to_json()).map_err(|e| e.to_string())?;
    fs::write(&text_path, report.to_text(baseline_p99_ns)).map_err(|e| e.to_string())?;
    println!("wrote {}", json_path.display());
    println!("wrote {}", text_path.display());
    Ok(())
}

fn run() -> Result<(), String> {
    let Some(opts) = parse_args()? else {
        return Ok(());
    };

    let mut baseline_p99_ns = None;
    if opts.mode == Mode::Check {
        let baseline_path = opts.results_dir.join("baseline.json");
        let baseline_json = fs::read_to_string(&baseline_path).map_err(|error| {
            format!(
                "missing baseline at {}; run with --mode baseline first ({error})",
                baseline_path.display()
            )
        })?;
        baseline_p99_ns = Some(parse_baseline_p99(&baseline_json)?);
    }

    let report = collect_report(&opts)?;
    println!("{}", report.to_text(baseline_p99_ns));

    if let Some(baseline) = baseline_p99_ns {
        let allowed = allowed_p99(baseline);
        if report.tick.p99_ns > allowed {
            write_report(&opts, &report, baseline_p99_ns)?;
            return Err(format!(
                "p99 tick regression: {} ns > {} ns (baseline {} ns, +{}%)",
                report.tick.p99_ns, allowed, baseline, P99_REGRESSION_LIMIT_PERCENT
            ));
        }
        println!(
            "p99 tick check passed: {} ns <= {} ns (baseline {} ns)",
            report.tick.p99_ns, allowed, baseline
        );
    }

    write_report(&opts, &report, baseline_p99_ns)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bench: {error}");
            ExitCode::FAILURE
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests for the pure helpers.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_helper_handles_small_samples() {
        let stats = stats_from_samples(&[
            Duration::from_nanos(1),
            Duration::from_nanos(2),
            Duration::from_nanos(3),
            Duration::from_nanos(4),
        ]);
        assert_eq!(stats.samples, 4);
        assert_eq!(stats.p50_ns, 2);
        assert_eq!(stats.p99_ns, 3);
        assert_eq!(stats.max_ns, 4);
        assert_eq!(stats_from_samples(&[]), Stats::default());
    }

    #[test]
    fn json_escaping_is_stable() {
        assert_eq!(json_string("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
    }

    #[test]
    fn frame_round_trip_preserves_packet() {
        let body = axion_protocol::packets::play_update_time(42);
        let frame = frame_packet(play::UPDATE_TIME, &body);
        let (id, decoded) = decode_frame(&frame).unwrap();
        assert_eq!(id, play::UPDATE_TIME);
        assert_eq!(decoded, body);
    }

    #[test]
    fn baseline_parser_finds_tick_p99() {
        let json = "{\"config\": {\"ticks\": 240}, \"tick\": {\"samples\": 3, \"p99_ns\": 12345}}";
        assert_eq!(parse_baseline_p99(json).unwrap(), 12_345);
    }

    #[test]
    fn counting_allocator_observes_allocation() {
        let before = allocation_snapshot();
        let (_, delta) = with_allocation_counting(|| {
            let values: Vec<u64> = (0..32).collect();
            std::hint::black_box(values);
        });
        assert!(delta.allocs > 0);
        assert!(after_snapshot_greater(before, delta));
    }

    fn after_snapshot_greater(before: AllocSnapshot, delta: AllocSnapshot) -> bool {
        before.allocs + delta.allocs > before.allocs && delta.live_bytes != u64::MAX
    }

    #[test]
    fn p99_allowance_has_ten_percent_headroom() {
        assert_eq!(allowed_p99(1_000), 1_100);
    }
}
