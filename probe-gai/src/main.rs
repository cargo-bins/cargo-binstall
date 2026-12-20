//! Probes GetAddrInfoExW / GetAddrInfoExCancel behaviour on Windows.
use std::{
    cell::Cell,
    collections::BTreeMap,
    mem::zeroed,
    net::{Ipv4Addr, Ipv6Addr},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use windows_sys::Win32::{
    Foundation::HANDLE,
    Networking::WinSock::*,
    System::{IO::OVERLAPPED, Threading::{GetCurrentThreadId, Sleep}},
};

type Entry = (i32, i32, i32, String);

#[repr(C)]
struct Ctx {
    ov: OVERLAPPED,
    name: Vec<u16>,
    hints: ADDRINFOEXW,
    result: *mut ADDRINFOEXW,
    tx: mpsc::Sender<Done>,
    sleep_ms: u32,
}

struct Done {
    error: u32,
    thread: u32,
    in_cancel: bool,
    entries: Vec<Entry>,
}

thread_local! { static IN_CANCEL: Cell<bool> = const { Cell::new(false) }; }
static ENTERED: AtomicBool = AtomicBool::new(false);
static FINISHED: AtomicBool = AtomicBool::new(false);
static CALLBACKS: AtomicU32 = AtomicU32::new(0);

unsafe fn entries(mut p: *const ADDRINFOEXW) -> Vec<Entry> {
    let mut v = Vec::new();
    while let Some(e) = unsafe { p.as_ref() } {
        let a = if e.ai_family == AF_INET as i32 {
            let s = unsafe { &*e.ai_addr.cast::<SOCKADDR_IN>() };
            Ipv4Addr::from(u32::from_be(unsafe { s.sin_addr.S_un.S_addr })).to_string()
        } else if e.ai_family == AF_INET6 as i32 {
            let s = unsafe { &*e.ai_addr.cast::<SOCKADDR_IN6>() };
            format!("{}%{}", Ipv6Addr::from(unsafe { s.sin6_addr.u.Byte }), unsafe { s.Anonymous.sin6_scope_id })
        } else {
            format!("family {}", e.ai_family)
        };
        v.push((e.ai_family, e.ai_socktype, e.ai_protocol, a));
        p = e.ai_next;
    }
    v
}

unsafe extern "system" fn completed(error: u32, _b: u32, ov: *const OVERLAPPED) {
    CALLBACKS.fetch_add(1, Ordering::SeqCst);
    let ctx = unsafe { Box::from_raw(ov.cast::<Ctx>().cast_mut()) };
    if ctx.sleep_ms > 0 {
        ENTERED.store(true, Ordering::SeqCst);
        unsafe { Sleep(ctx.sleep_ms) };
        FINISHED.store(true, Ordering::SeqCst);
    }
    finish(ctx, error);
}

fn finish(ctx: Box<Ctx>, error: u32) {
    let e = if error == 0 { unsafe { entries(ctx.result) } } else { Vec::new() };
    if !ctx.result.is_null() {
        unsafe { FreeAddrInfoExW(ctx.result) };
    }
    let _ = ctx.tx.send(Done { error, thread: unsafe { GetCurrentThreadId() }, in_cancel: IN_CANCEL.with(|c| c.get()), entries: e });
}

/// Starts a lookup; returns (immediate return code, handle value, receiver).
fn start(name: &str, socktype: i32, sleep_ms: u32, handle: *mut HANDLE) -> (i32, mpsc::Receiver<Done>) {
    let (tx, rx) = mpsc::channel();
    let ctx = Box::into_raw(Box::new(Ctx {
        ov: unsafe { zeroed() },
        name: name.encode_utf16().chain([0]).collect(),
        hints: ADDRINFOEXW { ai_family: AF_UNSPEC as i32, ai_socktype: socktype, ..unsafe { zeroed() } },
        result: null_mut(),
        tx,
        sleep_ms,
    }));
    let rc = unsafe {
        GetAddrInfoExW((*ctx).name.as_ptr(), null(), NS_DNS, null(), &raw const (*ctx).hints, &raw mut (*ctx).result, null(), &raw const (*ctx).ov, Some(completed), handle)
    };
    if rc != WSA_IO_PENDING {
        finish(unsafe { Box::from_raw(ctx) }, rc as u32);
    }
    (rc, rx)
}

fn cancel(h: *const HANDLE) -> (i32, Duration) {
    IN_CANCEL.with(|c| c.set(true));
    let t = Instant::now();
    let rc = unsafe { GetAddrInfoExCancel(h) };
    let d = t.elapsed();
    IN_CANCEL.with(|c| c.set(false));
    (rc, d)
}

fn uncached(i: usize) -> String {
    let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
    format!("probe-{run}-{i}.example.com")
}

const SENTINEL: HANDLE = 0xdead_beef_usize as HANDLE;

fn main() {
    let mut data = unsafe { zeroed() };
    assert_eq!(unsafe { WSAStartup(0x202, &mut data) }, 0);
    let me = unsafe { GetCurrentThreadId() };

    // A: does cancel wait for a running completion routine?
    println!("== A: cancel while completion routine runs (routine sleeps 2 s)");
    for trial in 0..3 {
        ENTERED.store(false, Ordering::SeqCst);
        FINISHED.store(false, Ordering::SeqCst);
        let mut h: HANDLE = null_mut();
        let (rc, rx) = start(&uncached(1000 + trial), SOCK_STREAM, 2000, &mut h);
        if rc != WSA_IO_PENDING { println!("not pending: {rc}"); continue; }
        let t = Instant::now();
        while !ENTERED.load(Ordering::SeqCst) {
            if t.elapsed() > Duration::from_secs(20) { break; }
            std::hint::spin_loop();
        }
        let (crc, d) = cancel(&h);
        let fin = FINISHED.load(Ordering::SeqCst);
        let done = rx.recv().unwrap();
        println!("trial {trial}: handle {h:?} cancel rc {crc} took {d:?}, routine finished before cancel returned: {fin}, routine error {}", done.error);
    }

    // B: is the routine called synchronously inside GetAddrInfoExCancel?
    println!("== B: immediate cancel of a pending lookup");
    let mut stats: BTreeMap<String, usize> = BTreeMap::new();
    for i in 0..200 {
        let mut h: HANDLE = null_mut();
        let (rc, rx) = start(&uncached(i), SOCK_STREAM, 0, &mut h);
        if rc != WSA_IO_PENDING { *stats.entry(format!("not pending {rc}")).or_default() += 1; continue; }
        let (crc, d) = cancel(&h);
        let done = rx.recv().unwrap();
        let k = format!("cancel rc {crc}, routine error {}, same thread {}, inside cancel {}, slow(>50ms) {}", done.error, done.thread == me, done.in_cancel, d > Duration::from_millis(50));
        *stats.entry(k).or_default() += 1;
    }
    for (k, v) in &stats { println!("{v:5} x {k}"); }

    // C: handle values.
    println!("== C: handle values");
    // C1: immediate (localhost) lookups: is the handle written? 
    let mut written = 0;
    let mut vals = Vec::new();
    for _ in 0..1000 {
        let mut h: HANDLE = SENTINEL;
        let (rc, rx) = start("localhost", SOCK_STREAM, 0, &mut h);
        let _ = rx.recv().unwrap();
        if rc == WSA_IO_PENDING { println!("localhost pending!"); }
        if h != SENTINEL { written += 1; vals.push(h as usize); }
    }
    println!("localhost: handle written in {written}/1000; first {:x?} last {:x?}", vals.first(), vals.last());
    // C2: stale cancel after completion; concurrent batches; reuse.
    let mut all: Vec<usize> = Vec::new();
    let mut stale = BTreeMap::<i32, usize>::new();
    let mut seq = 0;
    for batch in 0..40 {
        let mut hs: Vec<Box<HANDLE>> = Vec::new();
        let mut rxs = Vec::new();
        for _ in 0..100 {
            let mut h = Box::new(null_mut());
            let (rc, rx) = start(&uncached(10_000 + seq), SOCK_STREAM, 0, &mut *h);
            seq += 1;
            if rc == WSA_IO_PENDING { all.push(*h as usize); hs.push(h); rxs.push(rx); }
        }
        if batch % 2 == 0 {
            for h in &hs { cancel(&**h); }
        }
        for rx in rxs { rx.recv().unwrap(); }
        // Every call is over: a late cancel of each handle.
        for h in &hs { *stale.entry(cancel(&**h).0).or_default() += 1; }
    }
    let mut sorted = all.clone();
    sorted.sort();
    sorted.dedup();
    let increasing = all.windows(2).filter(|w| w[1] <= w[0]).count();
    println!("pending handles: {} total, {} distinct, {} non-increasing steps, min {:#x} max {:#x}", all.len(), sorted.len(), increasing, sorted[0], sorted[sorted.len() - 1]);
    println!("first 10 {:x?}", &all[..10]);
    println!("late cancel return codes: {stale:?}");
    // C3: many start+cancel cycles, check wrap / reuse.
    let n: usize = std::env::var("PROBE_CYCLES").ok().and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let t = Instant::now();
    let mut prev = 0usize;
    let mut nonincr = 0;
    let mut first = None;
    for i in 0..n {
        let mut h: HANDLE = null_mut();
        let (rc, rx) = start(&uncached(100_000 + i), SOCK_STREAM, 0, &mut h);
        if rc != WSA_IO_PENDING { continue; }
        cancel(&h);
        rx.recv().unwrap();
        let v = h as usize;
        first.get_or_insert(v);
        if v <= prev { nonincr += 1; if nonincr < 5 { println!("non-increasing: {prev:#x} -> {v:#x} at {i}"); } }
        prev = v;
    }
    println!("{n} start+cancel cycles in {:?}: first {:x?} last {prev:#x}, non-increasing {nonincr}", t.elapsed(), first);
    println!("callbacks so far {}", CALLBACKS.load(Ordering::SeqCst));

    // D: socket type 0 vs SOCK_STREAM.
    println!("== D: ai_socktype 0 vs SOCK_STREAM");
    let computer = std::env::var("COMPUTERNAME").unwrap();
    let names = ["localhost", computer.as_str(), "127.0.0.1", "::1", "binstall-dup.example", "binstall-hosts-test.example",
        "example.com", "dns.google", "one.one.one.one", "ipv6.google.com", "xn--mnchen-3ya.de", "www.microsoft.com", "github.com"];
    for name in names {
        let mut res = Vec::new();
        for st in [0, SOCK_STREAM, SOCK_DGRAM] {
            let (_rc, rx) = start(name, st, 0, null_mut());
            let d = rx.recv().unwrap();
            res.push((st, d.error, d.entries));
        }
        let addrs = |e: &Vec<Entry>| e.iter().map(|x| x.3.clone()).collect::<Vec<_>>();
        let dup = |e: &Vec<Entry>| { let mut a = addrs(e); let n = a.len(); a.sort(); a.dedup(); n - a.len() };
        println!("{name}: st0 err {} n {} dups {} | stream err {} n {} dups {} | dgram err {} n {} | st0 addrs == stream addrs (ordered): {} | st0 socktypes {:?}",
            res[0].1, res[0].2.len(), dup(&res[0].2), res[1].1, res[1].2.len(), dup(&res[1].2), res[2].1, res[2].2.len(),
            addrs(&res[0].2) == addrs(&res[1].2), res[0].2.iter().map(|e| (e.1, e.2)).collect::<Vec<_>>());
        if addrs(&res[0].2) != addrs(&res[1].2) {
            println!("   st0 {:?}\n   stream {:?}", res[0].2, res[1].2);
        }
    }
    // getaddrinfo (ws2_32) with socktype 0 for comparison.
    for name in ["localhost", computer.as_str(), "binstall-dup.example", "example.com"] {
        let c = std::ffi::CString::new(name).unwrap();
        let hints = ADDRINFOA { ai_family: AF_UNSPEC as i32, ..unsafe { zeroed() } };
        let mut r: *mut ADDRINFOA = null_mut();
        let rc = unsafe { getaddrinfo(c.as_ptr().cast(), null(), &hints, &mut r) };
        let mut n = 0;
        let mut p = r;
        let mut types = Vec::new();
        while let Some(e) = unsafe { p.as_ref() } { n += 1; types.push((e.ai_family, e.ai_socktype)); p = e.ai_next; }
        if !r.is_null() { unsafe { freeaddrinfo(r) }; }
        println!("getaddrinfo socktype 0 {name}: rc {rc} n {n} {types:?}");
    }
}
