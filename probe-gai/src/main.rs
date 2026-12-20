#![allow(warnings)]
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

    // E: cancel racing the answer: does a cancel ever wait for a running routine?
    println!("== E: cancel at varying delays, routine sleeps 20 ms when not inside cancel");
    let mut stats: BTreeMap<String, (usize, Duration)> = BTreeMap::new();
    let mut max_any = Duration::ZERO;
    for i in 0..1500 {
        ENTERED.store(false, Ordering::SeqCst);
        let mut h: HANDLE = null_mut();
        let (rc, rx) = start(&uncached(200_000 + i), SOCK_STREAM, 20, &mut h);
        if rc != WSA_IO_PENDING { *stats.entry(format!("not pending {rc}")).or_default() = (0, Duration::ZERO); continue; }
        let delay = Duration::from_micros((i as u64 % 100) * 100);
        let t = Instant::now();
        while t.elapsed() < delay { std::hint::spin_loop(); }
        let entered_before = ENTERED.load(Ordering::SeqCst);
        let (crc, d) = cancel(&h);
        let done = rx.recv().unwrap();
        max_any = max_any.max(d);
        let k = format!("cancel rc {crc}, routine error {}, inside cancel {}, routine entered before cancel {}", done.error, done.in_cancel, entered_before);
        let e = stats.entry(k).or_default();
        e.0 += 1;
        e.1 = e.1.max(d);
    }
    for (k, (n, max)) in &stats { println!("{n:5} x {k}, max cancel time {max:?}"); }
    println!("max cancel time overall {max_any:?}");

    // C4: handle counter over many localhost lookups (wrap / reuse?).
    let n: usize = std::env::var("PROBE_CYCLES").ok().and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let t = Instant::now();
    let mut prev = 0usize;
    let mut nonincr = 0;
    let mut first = None;
    let mut pending = 0;
    for i in 0..n {
        let mut h: HANDLE = null_mut();
        let (rc, rx) = start("localhost", SOCK_STREAM, 0, &mut h);
        rx.recv().unwrap();
        if rc != WSA_IO_PENDING { continue; }
        pending += 1;
        let v = h as usize;
        first.get_or_insert(v);
        if v <= prev { nonincr += 1; if nonincr < 10 { println!("non-increasing: {prev:#x} -> {v:#x} at {i}"); } }
        prev = v;
    }
    println!("{n} localhost lookups ({pending} pending) in {:?}: first handle {:x?} last {prev:#x}, non-increasing {nonincr}", t.elapsed(), first);

}
