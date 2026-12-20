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
        ADDRINFOEXW, AF_INET, AF_INET6, AF_UNSPEC, FreeAddrInfoExW, GetAddrInfoExW, NS_DNS,
        SOCK_STREAM, SOCKADDR_IN, SOCKADDR_IN6, WSA_IO_PENDING, WSAStartup,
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
    result: AddrInfoList,
    answer: oneshot::Sender<Answer>,
}

/// Starts the lookup of `name`. The lookup is not cancelled if the receiver
/// is dropped: the DNS Client service times it out on its own.
fn lookup(name: &str) -> io::Result<oneshot::Receiver<Answer>> {
    if name.contains('\0') {
        // The wide string would end there and another name be resolved.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "host name contains a NUL byte",
        ));
    }
    wsa_startup()?;

    let (answer, receiver) = oneshot::channel();
    let query = Box::into_raw(Box::new(Query {
        // SAFETY: plain C structs, all zeros is their initial value.
        overlapped: unsafe { zeroed() },
        name: name.encode_utf16().chain([0]).collect(),
        // Like std: any address family, and `SOCK_STREAM` so that each address
        // comes once instead of once per socket type.
        hints: ADDRINFOEXW {
            ai_family: AF_UNSPEC.into(),
            ai_socktype: SOCK_STREAM,
            // SAFETY: as above.
            ..unsafe { zeroed() }
        },
        result: AddrInfoList(null_mut()),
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
            &raw mut (*query).result.0,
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
            Ok(unsafe { socket_addrs(self.result.0) })
        } else {
            Err(io::Error::from_raw_os_error(error))
        };
        // An error means that the lookup was dropped: nobody wants the answer.
        let _ = self.answer.send(answer);
    }
}

/// The list that `GetAddrInfoExW` allocates, freed on drop.
struct AddrInfoList(*mut ADDRINFOEXW);

impl Drop for AddrInfoList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated by `GetAddrInfoExW`, and only freed here.
            unsafe { FreeAddrInfoExW(self.0) };
        }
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
    use std::{collections::BTreeSet, net::ToSocketAddrs, str::FromStr, time::Duration};

    use super::*;

    type BoxError = Box<dyn std::error::Error + Send + Sync>;

    async fn resolve(name: &str) -> Result<Vec<SocketAddr>, BoxError> {
        Ok(WindowsResolver
            .resolve(Name::from_str(name).unwrap())
            .await?
            .collect())
    }

    /// How [`check_matches_getaddrinfo`] compares the two answers.
    #[derive(Clone, Copy, PartialEq)]
    enum Compare {
        /// Same addresses in the same order, which is the order hyper
        /// tries them in, or the same error. For names that the DNS servers
        /// are not asked for.
        Ordered,
        /// Same set of addresses, or both fail. Both ask the DNS Client
        /// service and its cache, but a short TTL can expire between the two
        /// lookups, and the order of a DNS answer may change. The errors can
        /// differ: for an IPv6-only name on a host without IPv6,
        /// `GetAddrInfoExW` fails with `WSANO_DATA` and `getaddrinfo` with
        /// `WSAHOST_NOT_FOUND`.
        Set,
    }

    /// Resolves `name` with `GetAddrInfoExW` and with the C `getaddrinfo`
    /// (through std, on a blocking thread, as reqwest did before) and checks
    /// that both find the same addresses, or both fail.
    async fn check_matches_getaddrinfo(name: &str, compare: Compare) -> Vec<SocketAddr> {
        let native = resolve(name).await;
        let gai = {
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || (name.as_str(), 0).to_socket_addrs())
                .await
                .unwrap()
        };
        match (native, gai) {
            (Ok(native), Ok(gai)) => {
                let gai: Vec<_> = gai.collect();
                match compare {
                    Compare::Ordered => assert_eq!(native, gai, "{name:?}"),
                    Compare::Set => assert_eq!(
                        native.iter().collect::<BTreeSet<_>>(),
                        gai.iter().collect::<BTreeSet<_>>(),
                        "{name:?}"
                    ),
                }
                native
            }
            (Err(native), Err(gai)) => {
                let native = native.downcast::<io::Error>().unwrap();
                if compare == Compare::Ordered {
                    assert_eq!(
                        native.raw_os_error(),
                        gai.raw_os_error(),
                        "{name:?}: GetAddrInfoExW {native:?}, getaddrinfo {gai:?}"
                    );
                }
                Vec::new()
            }
            (native, gai) => panic!("{name:?}: GetAddrInfoExW {native:?}, getaddrinfo {gai:?}"),
        }
    }

    async fn check_localhost() {
        let addrs = check_matches_getaddrinfo("localhost", Compare::Ordered).await;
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

    #[tokio::test]
    async fn matches_getaddrinfo_offline() {
        let computer = std::env::var("COMPUTERNAME").unwrap();
        for name in [
            "127.0.0.1",
            "::1",
            "LOCALHOST",
            "localhost.",
            computer.as_str(),
            "",
            "does-not-exist.invalid",
            "bad..name",
            &"a".repeat(64),
        ] {
            check_matches_getaddrinfo(name, Compare::Ordered).await;
        }
        assert!(
            !check_matches_getaddrinfo(&computer, Compare::Ordered)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn fails_on_unknown_name() {
        resolve("does-not-exist.invalid").await.unwrap_err();
    }

    #[tokio::test]
    async fn refuses_nul_in_name() {
        let err = resolve("localhost\0.example.com").await.unwrap_err();
        let err = err.downcast::<io::Error>().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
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

    /// These answers are local and probably come at once, without the
    /// completion routine; `resolves_concurrently_online` covers that.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolves_concurrently() {
        let lookups: Vec<_> = (0..200)
            .map(|i| tokio::spawn(resolve(if i % 2 == 0 { "localhost" } else { "::1" })))
            .collect();
        for lookup in lookups {
            assert!(!lookup.await.unwrap().unwrap().is_empty());
        }
    }

    /// Unlike `localhost`, these go to the DNS servers, so the calls are
    /// usually pending.
    #[tokio::test]
    #[ignore = "needs network access"]
    async fn matches_getaddrinfo_online() {
        for name in [
            "example.net",
            "EXAMPLE.ORG",
            "example.com.",
            "one.one.one.one",
            "dns.google",
            "ipv6.google.com",
            // münchen.de, an IDN that exists.
            "xn--mnchen-3ya.de",
            "nxdomain.example.com",
        ] {
            check_matches_getaddrinfo(name, Compare::Set).await;
        }
        assert!(
            !check_matches_getaddrinfo("xn--mnchen-3ya.de", Compare::Set)
                .await
                .is_empty()
        );
    }

    /// Needs `127.0.0.42 binstall-hosts-test.example` in the hosts file.
    #[tokio::test]
    #[ignore = "needs a hosts file entry"]
    async fn matches_getaddrinfo_hosts_file() {
        let addrs =
            check_matches_getaddrinfo("binstall-hosts-test.example", Compare::Ordered).await;
        assert_eq!(addrs, ["127.0.0.42:0".parse::<SocketAddr>().unwrap()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs network access"]
    async fn resolves_concurrently_online() {
        let names = [
            "example.com",
            "example.net",
            "example.org",
            "one.one.one.one",
        ];
        let lookups: Vec<_> = (0..200)
            .map(|i| tokio::spawn(resolve(names[i % names.len()])))
            .collect();
        for lookup in lookups {
            assert!(!lookup.await.unwrap().unwrap().is_empty());
        }
    }
}
