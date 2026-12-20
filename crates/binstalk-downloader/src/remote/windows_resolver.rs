//! [`DnsResolver::System`](super::DnsResolver::System) on Windows:
//! `GetAddrInfoExW` in its asynchronous mode.
//!
//! It asks the DNS Client service just like `getaddrinfo` does, so it gets the
//! same answers (DNS cache, NRPT / VPN rules, encrypted DNS), but no thread
//! waits for the answer.

use std::{
    io,
    mem::zeroed,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    ptr::{null, null_mut},
    sync::OnceLock,
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Networking::WinSock::{
        ADDRINFOEXW, AF_INET, AF_INET6, AF_UNSPEC, FreeAddrInfoExW, GetAddrInfoExW, IPPROTO_TCP,
        NS_DNS, SOCK_STREAM, SOCKADDR_IN, SOCKADDR_IN6, WSA_IO_PENDING, WSAStartup,
    },
    System::IO::OVERLAPPED,
};

#[derive(Debug, Default)]
pub(super) struct WindowsResolver;

impl Resolve for WindowsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let answer = lookup(name.as_str());
        Box::pin(async move {
            let addrs = answer?
                .await
                .map_err(|_| io::Error::other("GetAddrInfoExW never completed"))??;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

type Answer = io::Result<Vec<SocketAddr>>;

/// One `GetAddrInfoExW` call. It is leaked while the call is pending and
/// freed by the completion routine, so it outlives a dropped lookup.
#[repr(C)]
struct Query {
    /// First, so that the completion routine can turn the `OVERLAPPED`
    /// pointer it gets back into the `Query`.
    overlapped: OVERLAPPED,
    name: Vec<u16>,
    hints: ADDRINFOEXW,
    result: *mut ADDRINFOEXW,
    answer: oneshot::Sender<Answer>,
}

/// Starts the lookup of `name`. The lookup is not cancelled if the receiver
/// is dropped: the DNS Client service times it out on its own.
fn lookup(name: &str) -> io::Result<oneshot::Receiver<Answer>> {
    wsa_startup()?;

    let (answer, receiver) = oneshot::channel();
    let query = Box::into_raw(Box::new(Query {
        // SAFETY: plain C structs, all zeros is their initial value.
        overlapped: unsafe { zeroed() },
        name: name.encode_utf16().chain([0]).collect(),
        hints: ADDRINFOEXW {
            ai_family: AF_UNSPEC.into(),
            ai_socktype: SOCK_STREAM,
            ai_protocol: IPPROTO_TCP,
            // SAFETY: as above.
            ..unsafe { zeroed() }
        },
        result: null_mut(),
        answer,
    }));

    // SAFETY: every pointer points into `query`, which stays alive until
    // the completion routine frees it, or until we free it below when the
    // call completes at once (then the completion routine is not called).
    let error = unsafe {
        GetAddrInfoExW(
            (*query).name.as_ptr(),
            null(),
            NS_DNS,
            null(),
            &raw const (*query).hints,
            &raw mut (*query).result,
            null(),
            (&raw mut (*query).overlapped).cast_const(),
            Some(completed),
            null_mut(),
        )
    };
    if error != WSA_IO_PENDING {
        // SAFETY: the call is over, nothing else owns `query`.
        unsafe { *Box::from_raw(query) }.finish(error);
    }

    Ok(receiver)
}

unsafe extern "system" fn completed(error: u32, _bytes: u32, overlapped: *const OVERLAPPED) {
    // SAFETY: `overlapped` is the first field of the `Query` leaked in `lookup`,
    // and the completion routine is called once per call.
    let query = unsafe { *Box::from_raw(overlapped.cast::<Query>().cast_mut()) };
    query.finish(error as i32);
}

impl Query {
    fn finish(self, error: i32) {
        let answer = if error == 0 {
            // SAFETY: `GetAddrInfoExW` succeeded, so `result` is its list.
            Ok(unsafe { socket_addrs(self.result) })
        } else {
            Err(io::Error::from_raw_os_error(error))
        };
        if !self.result.is_null() {
            // SAFETY: allocated by `GetAddrInfoExW`, freed only here.
            unsafe { FreeAddrInfoExW(self.result) };
        }
        // An error means that the lookup was dropped: nobody wants the answer.
        let _ = self.answer.send(answer);
    }
}

/// # Safety
///
/// `info` must be null or a list returned by `GetAddrInfoExW`.
unsafe fn socket_addrs(mut info: *const ADDRINFOEXW) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    // SAFETY: see the function's safety section.
    while let Some(entry) = unsafe { info.as_ref() } {
        let addr = entry.ai_addr.cast_const();
        if entry.ai_family == i32::from(AF_INET) {
            // SAFETY: an `AF_INET` entry holds a `SOCKADDR_IN`.
            let addr = unsafe { &*addr.cast::<SOCKADDR_IN>() };
            // SAFETY: every variant of the union is the same 4 bytes.
            let ip = unsafe { addr.sin_addr.S_un.S_addr };
            addrs.push(SocketAddrV4::new(Ipv4Addr::from(u32::from_be(ip)), 0).into());
        } else if entry.ai_family == i32::from(AF_INET6) {
            // SAFETY: an `AF_INET6` entry holds a `SOCKADDR_IN6`.
            let addr = unsafe { &*addr.cast::<SOCKADDR_IN6>() };
            // SAFETY: every variant of the unions is the same bytes.
            let (ip, scope_id) = unsafe { (addr.sin6_addr.u.Byte, addr.Anonymous.sin6_scope_id) };
            addrs.push(SocketAddrV6::new(Ipv6Addr::from(ip), 0, 0, scope_id).into());
        }
        info = entry.ai_next;
    }
    addrs
}

/// `GetAddrInfoExW` needs Winsock to be started, which std only does once it
/// opens a socket. It is never cleaned up: the process exit does that.
fn wsa_startup() -> io::Result<()> {
    static STARTED: OnceLock<i32> = OnceLock::new();
    let error = *STARTED.get_or_init(|| {
        // SAFETY: plain C struct written by `WSAStartup`.
        let mut data = unsafe { zeroed() };
        // SAFETY: valid out pointer; asks for Winsock 2.2 like std does.
        unsafe { WSAStartup(0x202, &mut data) }
    });
    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::{str::FromStr, time::Duration};

    use super::*;

    async fn resolve(
        name: &str,
    ) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(WindowsResolver
            .resolve(Name::from_str(name).unwrap())
            .await?
            .collect())
    }

    async fn check_localhost() {
        let addrs = resolve("localhost").await.unwrap();
        assert!(
            addrs.iter().any(|addr| addr.ip().is_loopback()),
            "{addrs:?}"
        );
        assert!(addrs.iter().all(|addr| addr.port() == 0), "{addrs:?}");
    }

    #[tokio::test]
    async fn resolves_localhost() {
        check_localhost().await;
    }

    /// Unlike `localhost`, this goes to the DNS servers, so the call is usually
    /// pending (`survives_dropped_lookups` asks for another name).
    #[tokio::test]
    #[ignore = "needs network access"]
    async fn resolves_public_name() {
        assert!(!resolve("example.net").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn fails_on_unknown_name() {
        resolve("does-not-exist.invalid").await.unwrap_err();
    }

    #[tokio::test]
    async fn survives_dropped_lookups() {
        for _ in 0..16 {
            drop(WindowsResolver.resolve(Name::from_str("example.com").unwrap()));
        }
        // The completion routines run after the lookups are gone.
        tokio::time::sleep(Duration::from_secs(1)).await;
        check_localhost().await;
    }
}
