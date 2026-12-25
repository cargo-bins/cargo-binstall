use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(windows)]
use std::io;

use hickory_resolver::{
    TokioResolver as TokioAsyncResolver,
    config::{
        CLOUDFLARE, ConnectionConfig, GOOGLE, LookupIpStrategy, NameServerConfig,
        OpportunisticEncryption, ResolverConfig, ResolverOpts, ServerGroup,
    },
    lookup_ip::LookupIp,
    net::{DnsError, NetError, tls::default_provider},
    proto::{
        dnssec::TrustAnchors,
        rr::{Name as DnsName, RecordType},
    },
};

#[cfg(any(windows, target_vendor = "apple"))]
use hickory_resolver::system_conf;
use once_cell::sync::OnceCell;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rustls_crate::{
    ClientConfig, DEFAULT_VERSIONS, RootCertStore, SupportedProtocolVersion,
    pki_types::CertificateDer, version::TLS13,
};
use rustls_platform_verifier::Verifier;
use tracing::{debug, instrument, warn};

#[cfg(windows)]
use netdev::Interface;

use super::{HickoryDnsError, TLSVersion};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Clone)]
pub struct TrustDnsResolver(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    resolvers: OnceCell<Arc<Resolvers>>,
    /// As for reqwest, so that DoT trusts the same roots and TLS versions as HTTPS.
    min_tls: TLSVersion,
    root_certificates: Vec<CertificateDer<'static>>,
}

impl TrustDnsResolver {
    pub(super) fn new(
        min_tls: TLSVersion,
        root_certificates: Vec<CertificateDer<'static>>,
    ) -> Self {
        Self(Arc::new(Shared {
            resolvers: OnceCell::new(),
            min_tls,
            root_certificates,
        }))
    }
}

/// Lax DNSSEC: names are resolved without validation, and each name is validated once per
/// run in the background, so validation never delays or fails a lookup. A bogus answer is
/// warned about when the nameservers serve DNSSEC records. hickory drops a single address
/// family that fails validation while the other validates, so such a name is not warned about.
///
/// Nameservers that serve no DNSSEC records at all (WSL's DNS proxy, some routers) fail
/// every validation, so once a probe finds that, or validation times out, names are no
/// longer validated, like systemd-resolved's `DNSSEC=allow-downgrade`. This is per run, not
/// per nameserver: the configured nameservers are normally alike.
#[derive(Debug)]
struct Resolvers {
    /// Asks with the DNSSEC OK bit and checks each answer's DNSSEC chain of trust from the root.
    validating: TokioAsyncResolver,
    /// Asks without the DNSSEC OK bit and takes answers as they come, like before DNSSEC.
    plain: TokioAsyncResolver,
    /// Cleared once the nameservers turn out to serve no DNSSEC records, or validation
    /// times out.
    validate: AtomicBool,
    /// Names validated, or being validated.
    validated: Mutex<HashSet<Box<str>>>,
}

impl Resolvers {
    /// The nameservers are upgraded to DoT when a background probe finds them serving it
    /// with a certificate valid for their IP (RFC 9539 opportunistic encryption, but
    /// verified, which public resolvers such as Cloudflare's and Google's pass); without
    /// that, hickory never tries a nameserver's encrypted transports while UDP is listed.
    fn new(
        config: ResolverConfig,
        mut opts: ResolverOpts,
        trust_anchor: Arc<TrustAnchors>,
        tls: ClientConfig,
    ) -> Result<Self, BoxError> {
        opts.ip_strategy = LookupIpStrategy::Ipv6AndIpv4;

        let config = with_encrypted_transports(config);
        let builder = |validate| {
            let mut builder =
                TokioAsyncResolver::builder_with_config(config.clone(), Default::default())
                    .with_tls_config(tls.clone())
                    .with_opportunistic_encryption(OpportunisticEncryption::Enabled {
                        config: Default::default(),
                    });
            let builder_opts = builder.options_mut();
            *builder_opts = opts.clone();
            builder_opts.validate = validate;
            builder
        };

        Ok(Self {
            validating: builder(true).with_trust_anchor(trust_anchor).build()?,
            plain: builder(false).build()?,
            validate: AtomicBool::new(true),
            validated: Default::default(),
        })
    }

    /// Resolves `name` without validation, validating it in the background the first time.
    async fn lookup_ip(self: &Arc<Self>, name: &str) -> Result<LookupIp, NetError> {
        if self.validate.load(Ordering::Relaxed) {
            let mut validated = self.validated.lock().unwrap();
            if !validated.contains(name) {
                validated.insert(name.into());
                let this = self.clone();
                let name = name.to_owned();
                tokio::spawn(async move { this.check(&name).await });
            }
        }
        self.plain.lookup_ip(name).await
    }

    /// Validates `name`, warning about a bogus answer. Returns whether it validated.
    async fn check(&self, name: &str) -> bool {
        let err = match self.validating.lookup_ip(name).await {
            Ok(_) => return true,
            Err(err) => err,
        };
        if matches!(err, NetError::Dns(DnsError::DnssecBogus)) && self.probe_dnssec().await {
            warn!("DNSSEC validation failed for {name}");
        } else {
            debug!("DNSSEC validation of {name} failed: {err}");
            if matches!(err, NetError::Timeout) {
                debug!("Skipping DNSSEC validation for the rest of the run");
                self.validate.store(false, Ordering::Relaxed);
            }
        }
        false
    }

    /// Tells a bogus answer from nameservers that serve no DNSSEC records, clearing
    /// `validate` for the latter: the root zone is signed, so its NS RRset validates iff the
    /// nameservers pass DNSSEC records through. Once that NS RRset validates, later probes
    /// are answered from hickory's cache.
    async fn probe_dnssec(&self) -> bool {
        let probe = self
            .validating
            .lookup(DnsName::root(), RecordType::NS)
            .await;
        if let Err(err) = &probe {
            debug!("DNS server does not serve DNSSEC records ({err}), skipping DNSSEC validation");
            self.validate.store(false, Ordering::Relaxed);
        }
        probe.is_ok()
    }
}

impl Resolve for TrustDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            let resolver = resolver
                .0
                .resolvers
                .get_or_try_init(|| new_resolver(&resolver.0))
                .map_err(HickoryDnsError::new)?;

            let lookup = resolver
                .lookup_ip(name.as_str())
                .await
                .map_err(HickoryDnsError::new)?;
            let addrs: Addrs = Box::new(
                lookup
                    .iter()
                    .map(|ip| SocketAddr::new(ip, 0))
                    .collect::<Vec<_>>()
                    .into_iter(),
            );
            Ok(addrs)
        })
    }
}

/// Quad9's unfiltered service: unlike hickory's `QUAD9` (9.9.9.9), it does not answer
/// NXDOMAIN for domains on threat feeds, so all public nameservers answer alike. It still
/// validates DNSSEC, and Quad9's certificate names these IPs too.
const QUAD9_UNFILTERED: ServerGroup<'static> = ServerGroup {
    ips: &[
        IpAddr::V4(Ipv4Addr::new(9, 9, 9, 10)),
        IpAddr::V4(Ipv4Addr::new(149, 112, 112, 10)),
        IpAddr::V6(Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0, 0x10)),
        IpAddr::V6(Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0xfe, 0x10)),
    ],
    server_name: "dns10.quad9.net",
    path: "/dns-query",
};

/// Public DNS (Cloudflare, Google and Quad9), used as a last resort when no usable system
/// nameserver can be obtained. Upgraded to DoT by opportunistic encryption, like the
/// system nameservers.
fn public_dns_configs() -> (ResolverConfig, ResolverOpts) {
    let mut config = ResolverConfig::default();
    let mut opts = ResolverOpts::default();
    opts.timeout = Duration::from_millis(750);
    // TODO: also list DoQ, DoH3 and DoH (all served by Quad9, DoH3/DoH by Cloudflare, DoH
    // by Google) once hickory's opportunistic encryption supports DoH/DoH3 (0.26 only DoT
    // and DoQ) and probes the next encrypted transport when one fails (0.26 only the first).
    [CLOUDFLARE, GOOGLE, QUAD9_UNFILTERED]
        .iter()
        .flat_map(|provider| provider.udp_and_tcp())
        .for_each(|name_server| config.add_name_server(name_server));
    (config, opts)
}

/// Adds DoT to the (plain UDP/TCP) nameservers, for opportunistic encryption. hickory names
/// them by IP, as RFC 9539 does, and only ever probes the first encrypted transport listed.
fn with_encrypted_transports(config: ResolverConfig) -> ResolverConfig {
    let (domain, search, mut name_servers) = config.into_parts();
    for name_server in &mut name_servers {
        let ip = Arc::from(name_server.ip.to_string());
        name_server.connections.push(ConnectionConfig::tls(ip));
    }
    ResolverConfig::from_parts(domain, search, name_servers)
}

#[cfg(windows)]
fn get_system_configs() -> (ResolverConfig, ResolverOpts) {
    system_conf::read_system_conf().unwrap_or_else(|err| {
        debug!(
            "hickory-dns: failed to load system DNS configuration; \
            falling back to public DNS: {:?}",
            err
        );
        public_dns_configs()
    })
}

/// Build a resolver config from a parsed `resolv_conf::Config`, skipping scoped IPv6
/// nameservers (link-local with zone id, e.g. `fe80::1%en0`) that are unusable without
/// the scope id. Returns `None` when no usable nameservers remain.
#[cfg(unix)]
fn configs_from_resolv_conf(parsed: resolv_conf::Config) -> Option<(ResolverConfig, ResolverOpts)> {
    use std::str::FromStr as _;

    let nameservers: Vec<NameServerConfig> = parsed
        .nameservers
        .iter()
        // Drop scoped IPv6 nameservers for now: hickory only accepts socket addresses here,
        // so link-local entries with a zone id from resolv.conf cannot be represented.
        // Revisit this once hickory supports scoped nameserver addresses directly:
        // https://github.com/hickory-dns/hickory-dns/issues/3713
        .filter(|ip| !matches!(ip, resolv_conf::ScopedIp::V6(_, Some(_))))
        .map(|ip| NameServerConfig::udp_and_tcp(ip.into()))
        .collect();

    if nameservers.is_empty() {
        return None;
    }

    let domain = parsed
        .get_system_domain()
        .and_then(|d| DnsName::from_str(d.as_str()).ok());

    let search = parsed
        .get_last_search_or_domain()
        .filter(|s| *s != "--")
        .filter_map(|s| DnsName::from_str_relaxed(s).ok())
        .collect();

    let config = ResolverConfig::from_parts(domain, search, nameservers);

    let mut opts = ResolverOpts::default();
    opts.ndots = parsed.ndots as usize;
    opts.timeout = Duration::from_secs(u64::from(parsed.timeout));
    opts.attempts = parsed.attempts as usize;
    opts.edns0 = parsed.edns0;

    Some((config, opts))
}

/// Read `/etc/resolv.conf` and build a resolver config, keeping usable nameservers that
/// hickory's all-or-nothing `read_system_conf` would reject (e.g. scoped link-local IPv6
/// entries). This is our own parser, used in place of hickory's so a single unparseable
/// entry does not discard the whole configuration. Returns `None` when no usable
/// nameservers remain or the file cannot be read.
#[cfg(unix)]
#[expect(clippy::disallowed_methods, reason = "only read once, without an `Fs`")]
fn read_system_configs() -> Option<(ResolverConfig, ResolverOpts)> {
    let data = std::fs::read("/etc/resolv.conf").ok()?;
    let (parsed, errors) = resolv_conf::Config::parse_with_errors(&data);
    if !errors.is_empty() {
        debug!(
            "Ignoring {} resolv.conf parse error(s) while keeping usable nameservers:",
            errors.len()
        );
        errors.iter().for_each(|err| debug!("    {err:?}"));
    }
    let result = configs_from_resolv_conf(parsed);
    if let Some((ref config, _)) = result {
        debug!(
            "Loaded {} usable system nameserver(s) from /etc/resolv.conf",
            config.name_servers().len()
        );
    }
    result
}

/// macOS reads its authoritative DNS configuration from the System Configuration dynamic
/// store, not `/etc/resolv.conf`: hickory's `read_system_conf` compiles `apple.rs` on
/// `target_vendor = "apple"` and queries `State:/Network/Global/DNS`, while
/// `/etc/resolv.conf` is only a best-effort mirror. So prefer `read_system_conf` here and
/// keep its result whenever it parses. It is all-or-nothing, though — a single scoped
/// link-local IPv6 nameserver (e.g. `fe80::1%en0`) hard-fails the whole read with
/// "invalid IP address syntax" — and only then do we salvage parseable entries from the
/// `/etc/resolv.conf` mirror before falling back to public DNS.
/// See https://github.com/hickory-dns/hickory-dns/issues/3713.
#[cfg(target_vendor = "apple")]
fn get_configs() -> Result<(ResolverConfig, ResolverOpts), BoxError> {
    debug!("Using system DNS resolver configuration");
    if let Ok(configs) = system_conf::read_system_conf() {
        return Ok(configs);
    }

    debug!(
        "hickory-dns: failed to load system DNS configuration; \
        attempting to salvage parseable nameservers from /etc/resolv.conf"
    );
    Ok(read_system_configs().unwrap_or_else(|| {
        debug!("No usable system nameservers; falling back to public DNS");
        public_dns_configs()
    }))
}

/// On non-apple unix, hickory's `read_system_conf` (`unix.rs`) reads the same
/// `/etc/resolv.conf` our parser does, but via `resolv_conf`'s fail-fast `parse` and an
/// `ip.into()` that silently drops IPv6 zone ids. Our parser reads that file directly,
/// tolerates malformed lines, and keeps usable nameservers a scoped entry would otherwise
/// discard, so it is the sole primary path here with no hickory call to fall back from.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn get_configs() -> Result<(ResolverConfig, ResolverOpts), BoxError> {
    debug!("Using system DNS resolver configuration");
    Ok(read_system_configs().unwrap_or_else(|| {
        debug!("No usable system nameservers; falling back to public DNS");
        public_dns_configs()
    }))
}

#[cfg(windows)]
fn get_configs() -> Result<(ResolverConfig, ResolverOpts), BoxError> {
    debug!("Using custom DNS resolver configuration");
    let interface = get_default_interface()?;

    if interface.dns_servers.is_empty() {
        warn!("No DNS servers found on default interface; falling back to system DNS config");

        return Ok(get_system_configs());
    }

    let mut config = ResolverConfig::default();
    let mut opts = ResolverOpts::default();

    interface.dns_servers.into_iter().for_each(|addr| {
        tracing::trace!("Adding DNS server: {}", addr);
        // `Resolvers::new` adds DoT for opportunistic encryption.
        config.add_name_server(NameServerConfig::udp_and_tcp(addr));
    });

    opts.timeout = Duration::from_millis(750);

    Ok((config, opts))
}

#[instrument(skip_all)]
fn new_resolver(shared: &Shared) -> Result<Arc<Resolvers>, BoxError> {
    let (config, opts) = get_configs()?;

    debug!("Resolver configuration complete");

    let tls = dot_tls_config(shared.min_tls, &shared.root_certificates)?;
    Ok(Arc::new(Resolvers::new(
        config,
        opts,
        Default::default(),
        tls,
    )?))
}

/// The TLS config for DoT, built like reqwest's: the platform verifier, which also trusts
/// `--root-certificates`, and the same minimum TLS version.
fn dot_tls_config(
    min_tls: TLSVersion,
    root_certificates: &[CertificateDer<'static>],
) -> Result<ClientConfig, BoxError> {
    let provider = Arc::new(default_provider());
    let versions: &[&SupportedProtocolVersion] = if min_tls >= TLSVersion::TLS_1_3 {
        &[&TLS13]
    } else {
        DEFAULT_VERSIONS
    };
    #[cfg(not(target_os = "android"))]
    let verifier =
        Verifier::new_with_extra_roots(root_certificates.iter().cloned(), provider.clone());
    // reqwest's Client build fails on Android when given extra roots, so there are none here.
    #[cfg(target_os = "android")]
    let verifier = {
        let _ = root_certificates;
        Verifier::new(provider.clone())
    };
    let builder = ClientConfig::builder_with_provider(provider).with_protocol_versions(versions)?;
    let builder = match verifier {
        Ok(verifier) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier)),
        // No usable CA certificates (none at all, or an extra root webpki rejects): DoT
        // probes then fail verification and the nameservers stay on UDP/TCP.
        Err(err) => {
            debug!("No CA certificates for DoT: {err}");
            builder.with_root_certificates(RootCertStore::empty())
        }
    };
    Ok(builder.with_no_client_auth())
}

#[cfg(windows)]
#[instrument]
fn get_default_interface() -> Result<Interface, BoxError> {
    debug!("Retrieving default network interface");
    let interface = netdev::get_default_interface().map_err(|err| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("Failed to get default interface: {err}"),
        )
    })?;

    let name = interface
        .friendly_name
        .as_deref()
        .unwrap_or(interface.name.as_str());

    debug!(
        "Using interface {} (index {}) with {} DNS servers",
        name,
        interface.index,
        interface.dns_servers.len()
    );

    Ok(interface)
}

#[cfg(all(test, unix))]
mod tests {
    use super::configs_from_resolv_conf;
    use std::{net::IpAddr, time::Duration};

    fn nameserver_ips(resolv: &str) -> Vec<IpAddr> {
        let (parsed, _) = resolv_conf::Config::parse_with_errors(resolv.as_bytes());
        configs_from_resolv_conf(parsed)
            .map(|(cfg, _)| cfg.name_servers().iter().map(|ns| ns.ip).collect())
            .unwrap_or_default()
    }

    fn configs(
        resolv: &str,
    ) -> Option<(
        hickory_resolver::config::ResolverConfig,
        hickory_resolver::config::ResolverOpts,
    )> {
        let (parsed, _) = resolv_conf::Config::parse_with_errors(resolv.as_bytes());
        configs_from_resolv_conf(parsed)
    }

    #[test]
    fn skips_scoped_link_local_keeps_ipv4() {
        // The exact failure case on the affected macOS machine: a router-advertised
        // link-local IPv6 nameserver with a zone id that hickory cannot parse,
        // followed by a usable IPv4 nameserver.
        let resolv = "search home\n\
                      nameserver fe80::1%en0\n\
                      nameserver 192.168.1.254\n";
        assert_eq!(
            nameserver_ips(resolv),
            vec!["192.168.1.254".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn keeps_plain_ipv6_nameserver() {
        assert_eq!(
            nameserver_ips("nameserver 2606:4700:4700::1111\n"),
            vec!["2606:4700:4700::1111".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn all_scoped_yields_none() {
        // resolv_conf parses scoped addresses fine; configs_from_resolv_conf should
        // filter them all out and return None.
        let parsed =
            resolv_conf::Config::parse("nameserver fe80::1%en0\n".as_bytes()).expect("parse");
        assert!(configs_from_resolv_conf(parsed).is_none());
    }

    #[test]
    fn ignores_comments_and_other_directives() {
        let resolv = "# a comment\n\
                      domain example.com\n\
                      options edns0\n\
                      search a.example b.example\n\
                      nameserver 8.8.8.8\n";
        assert_eq!(
            nameserver_ips(resolv),
            vec!["8.8.8.8".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn salvages_nameservers_despite_malformed_lines() {
        let resolv = "nameserver fe80::1%en0\n\
                      search a.example b.example\n\
                      garbage line without keyword\n\
                      nameserver 8.8.8.8\n\
                      nameserver\n";
        assert_eq!(
            nameserver_ips(resolv),
            vec!["8.8.8.8".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn preserves_order_and_mix() {
        let resolv = "nameserver 1.1.1.1\n\
                      nameserver fe80::1%en0\n\
                      nameserver 2606:4700:4700::1111\n";
        assert_eq!(
            nameserver_ips(resolv),
            vec![
                "1.1.1.1".parse::<IpAddr>().unwrap(),
                "2606:4700:4700::1111".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn extracts_resolver_opts() {
        let resolv = "nameserver 8.8.8.8\n\
                      options ndots:3 timeout:2 attempts:4 edns0\n";
        let (_, opts) = configs(resolv).expect("should produce config");
        assert_eq!(opts.ndots, 3);
        assert_eq!(opts.timeout, Duration::from_secs(2));
        assert_eq!(opts.attempts, 4);
        assert!(opts.edns0);
    }

    /// DoT only: hickory only probes the first encrypted transport.
    #[test]
    fn nameservers_get_dot() {
        use hickory_resolver::net::xfer::Protocol;

        let (config, _) = configs("nameserver 192.0.2.1\n").unwrap();
        let config = super::with_encrypted_transports(config);
        let protocols: Vec<Protocol> = config.name_servers()[0]
            .connections
            .iter()
            .map(|c| c.protocol.to_protocol())
            .collect();
        assert_eq!(protocols, [Protocol::Udp, Protocol::Tcp, Protocol::Tls]);
    }
}

#[cfg(test)]
mod dnssec_tests {
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use hickory_resolver::{
        Hosts,
        config::{NameServerConfig, ResolverConfig, ResolverOpts},
        proto::{
            dnssec::{
                DnssecSigner, SigningKey, TrustAnchors,
                crypto::Ed25519SigningKey,
                rdata::{DNSKEY, DNSSECRData, NSEC, RRSIG},
            },
            op::{Message, ResponseCode},
            rr::{DNSClass, Name, RData, Record, RecordSet, RecordType, rdata},
        },
    };
    use tokio::net::UdpSocket;

    use super::{Resolvers, TLSVersion, dot_tls_config};

    type Zone = HashMap<(Name, RecordType), Vec<Record>>;

    #[derive(Default)]
    struct Queries {
        all: AtomicUsize,
        /// With the DNSSEC OK bit, so from the validating resolver.
        dnssec_ok: AtomicUsize,
    }

    /// Serves `zone` over UDP on 127.0.0.1, NSEC records in the authority section: SERVFAIL
    /// for `servfail.`, NOERROR with no records for anything else not in `zone`. Queries with
    /// the DNSSEC OK bit get no answer for `slow.`, or for any name with `drop_dnssec_ok`.
    /// Counts the queries it gets.
    async fn resolvers(
        zone: Zone,
        trust_anchor: TrustAnchors,
        drop_dnssec_ok: bool,
        opts: ResolverOpts,
        search: Vec<Name>,
    ) -> (Resolvers, Arc<Queries>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut name_server = NameServerConfig::udp(Ipv4Addr::LOCALHOST.into());
        name_server.connections[0].port = socket.local_addr().unwrap().port();
        let queries = Arc::new(Queries::default());
        let counter = queries.clone();
        tokio::spawn(async move {
            let mut buf = [0; 4096];
            loop {
                let (len, peer) = socket.recv_from(&mut buf).await.unwrap();
                let mut msg = Message::from_vec(&buf[..len]).unwrap().into_response();
                let query = msg.queries[0].clone();
                let dnssec_ok = msg.edns.as_ref().is_some_and(|edns| edns.flags().dnssec_ok);
                counter.all.fetch_add(1, Ordering::Relaxed);
                if dnssec_ok {
                    counter.dnssec_ok.fetch_add(1, Ordering::Relaxed);
                }
                if dnssec_ok && (drop_dnssec_ok || *query.name() == name("slow.")) {
                    continue;
                }
                msg.metadata.recursion_available = true;
                if *query.name() == name("servfail.") {
                    msg.metadata.response_code = ResponseCode::ServFail;
                }
                let key = (query.name().clone(), query.query_type());
                let records = zone.get(&key).cloned().unwrap_or_default();
                if records
                    .first()
                    .is_some_and(|r| r.record_type() == RecordType::NSEC)
                {
                    msg.authorities = records;
                } else {
                    msg.answers = records;
                }
                socket.send_to(&msg.to_vec().unwrap(), peer).await.unwrap();
            }
        });

        let config = ResolverConfig::from_parts(None, search, vec![name_server]);
        let tls = dot_tls_config(TLSVersion::TLS_1_2, &[]).unwrap();
        let resolvers = Resolvers::new(config, opts, Arc::new(trust_anchor), tls).unwrap();
        (resolvers, queries)
    }

    /// No cache, so that query counts show which resolver answered.
    fn uncached() -> ResolverOpts {
        let mut opts = ResolverOpts::default();
        opts.cache_size = 0;
        opts
    }

    fn name(s: &str) -> Name {
        Name::from_ascii(s).unwrap()
    }

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(192, 0, 2, last)
    }

    /// A and AAAA records, the AAAA being the IPv4-mapped address.
    fn host_records(host: &str, last: u8) -> [Record; 2] {
        [
            Record::from_rdata(name(host), 300, RData::A(ip(last).into())),
            Record::from_rdata(
                name(host),
                300,
                RData::AAAA(ip(last).to_ipv6_mapped().into()),
            ),
        ]
    }

    fn root_ns() -> Record {
        Record::from_rdata(Name::root(), 300, RData::NS(rdata::NS(name("ns."))))
    }

    async fn lookup(resolvers: &Arc<Resolvers>, host: &str) -> Result<Vec<IpAddr>, String> {
        resolvers
            .lookup_ip(host)
            .await
            .map(|lookup| lookup.iter().collect())
            .map_err(|err| err.to_string())
    }

    /// Both addresses of `host_records(_, last)`, IPv6 first like hickory's `Ipv6AndIpv4`.
    fn ips(last: u8) -> Vec<IpAddr> {
        vec![ip(last).to_ipv6_mapped().into(), ip(last).into()]
    }

    /// Like WSL: records are served, signatures are not.
    fn unsigned_zone() -> Zone {
        let mut zone = Zone::new();
        let records = [root_ns()]
            .into_iter()
            .chain(host_records("host.", 1))
            .chain(host_records("other.", 2));
        for record in records {
            zone.insert((record.name.clone(), record.record_type()), vec![record]);
        }
        zone
    }

    /// Validates `host.`, which turns validation off, so `other.` is resolved with one A and
    /// one AAAA query.
    async fn assert_downgraded(resolvers: Resolvers, queries: &Queries) {
        assert!(!resolvers.check("host.").await);
        assert!(!resolvers.validate.load(Ordering::Relaxed));

        let resolvers = Arc::new(resolvers);
        let before = queries.all.load(Ordering::Relaxed);
        assert_eq!(lookup(&resolvers, "other.").await.unwrap(), ips(2));
        assert_eq!(queries.all.load(Ordering::Relaxed) - before, 2);
        assert!(resolvers.validated.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn downgrades_without_dnssec_records() {
        let (resolvers, queries) = resolvers(
            unsigned_zone(),
            TrustAnchors::default(),
            false,
            uncached(),
            vec![],
        )
        .await;
        assert_downgraded(resolvers, &queries).await;
    }

    #[tokio::test]
    async fn downgrades_when_dnssec_queries_time_out() {
        let mut opts = uncached();
        opts.timeout = Duration::from_millis(100);
        opts.attempts = 1;
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts, vec![]).await;
        assert_downgraded(resolvers, &queries).await;
    }

    #[tokio::test]
    async fn lookups_do_not_wait_for_validation() {
        let mut opts = uncached();
        opts.timeout = Duration::from_secs(10);
        let (resolvers, _) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts, vec![]).await;
        let resolvers = Arc::new(resolvers);

        let start = Instant::now();
        assert_eq!(lookup(&resolvers, "host.").await.unwrap(), ips(1));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert!(resolvers.validated.lock().unwrap().contains("host."));
    }

    /// A root zone signed with a test key: `good.` is signed, `bad.` carries signatures over
    /// other addresses, `unsigned.` (like an intranet name) and `slow.` have no signatures,
    /// `mixed.` has a signed A and an unsigned AAAA, `v4only.` (`v6only.`) has a signed A
    /// (AAAA) and a proven absent AAAA (A), `v4bogus.` has a forged A and a proven absent AAAA,
    /// `intra.corp.` has unsigned records, `mirror.`, `mirror.corp.` and `intra.` are proven to
    /// have no addresses.
    fn signed_zone() -> (Zone, TrustAnchors) {
        let key =
            Ed25519SigningKey::from_pkcs8(&Ed25519SigningKey::generate_pkcs8().unwrap()).unwrap();
        let public_key = key.to_public_key().unwrap();
        let mut trust_anchor = TrustAnchors::empty();
        trust_anchor.insert(&public_key);
        let dnskey = DNSKEY::from_key(&public_key);
        let signer = DnssecSigner::new(
            dnskey.clone(),
            Box::new(key),
            Name::root(),
            Duration::from_secs(3600),
        );
        let inception = time::OffsetDateTime::now_utc() - Duration::from_secs(60);

        let mut zone = Zone::new();
        // Serves `served` for `query_type`, with a signature over `signed`.
        let mut add = |query_type: RecordType, served: Record, signed: Option<Record>| {
            let mut records = vec![served.clone()];
            if let Some(signed) = signed {
                let mut rrset = RecordSet::new(signed.name.clone(), signed.record_type(), 0);
                rrset.insert(signed, 0);
                let rrsig = RRSIG::from_rrset(&rrset, DNSClass::IN, inception, &signer).unwrap();
                records.push(Record::from_rdata(
                    served.name.clone(),
                    300,
                    RData::DNSSEC(DNSSECRData::RRSIG(rrsig)),
                ));
            }
            zone.insert((served.name.clone(), query_type), records);
        };
        let root_dnskey = Record::from_rdata(
            Name::root(),
            300,
            RData::DNSSEC(DNSSECRData::DNSKEY(dnskey)),
        );
        let [v4only, _] = host_records("v4only.", 6);
        let signed = [root_ns(), root_dnskey, v4only]
            .into_iter()
            .chain(host_records("good.", 1));
        for record in signed {
            add(record.record_type(), record.clone(), Some(record));
        }
        for (served, forged) in host_records("bad.", 2)
            .into_iter()
            .zip(host_records("bad.", 66))
        {
            add(served.record_type(), served, Some(forged));
        }
        for record in host_records("unsigned.", 3)
            .into_iter()
            .chain(host_records("slow.", 4))
        {
            add(record.record_type(), record, None);
        }
        let [a, aaaa] = host_records("mixed.", 5);
        add(RecordType::A, a.clone(), Some(a));
        add(RecordType::AAAA, aaaa, None);
        let [_, v6only] = host_records("v6only.", 7);
        add(RecordType::AAAA, v6only.clone(), Some(v6only));
        let [a, _] = host_records("v4bogus.", 8);
        let [forged, _] = host_records("v4bogus.", 88);
        add(RecordType::A, a, Some(forged));
        for record in host_records("intra.corp.", 10) {
            add(record.record_type(), record, None);
        }

        // NSEC records proving that their owner has only the listed types.
        let absent = [
            ("v4only.", &[RecordType::A][..], &[RecordType::AAAA][..]),
            ("v6only.", &[RecordType::AAAA], &[RecordType::A]),
            ("v4bogus.", &[RecordType::A], &[RecordType::AAAA]),
            ("mirror.", &[], &[RecordType::A, RecordType::AAAA]),
            ("mirror.corp.", &[], &[RecordType::A, RecordType::AAAA]),
            ("intra.", &[], &[RecordType::A, RecordType::AAAA]),
        ];
        for (host, types, absent) in absent {
            let types = types
                .iter()
                .copied()
                .chain([RecordType::RRSIG, RecordType::NSEC]);
            let nsec = Record::from_rdata(
                name(host),
                300,
                RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(name(host), types))),
            );
            for query_type in absent {
                add(*query_type, nsec.clone(), Some(nsec.clone()));
            }
        }

        (zone, trust_anchor)
    }

    #[tokio::test]
    async fn validates_with_dnssec_records() {
        let (zone, trust_anchor) = signed_zone();
        let mut opts = uncached();
        opts.timeout = Duration::from_millis(100);
        opts.attempts = 1;
        let (resolvers, _) = resolvers(zone, trust_anchor, false, opts, vec![]).await;

        for host in ["good.", "v4only.", "v6only."] {
            assert!(resolvers.check(host).await, "{host}");
        }
        // hickory drops the AAAA that fails validation.
        assert!(resolvers.check("mixed.").await);
        // Validation stays on after names that fail it, bogus or not.
        for host in ["bad.", "unsigned.", "v4bogus.", "servfail.", "slow."] {
            assert!(!resolvers.check(host).await, "{host}");
            if host != "slow." {
                assert!(resolvers.validate.load(Ordering::Relaxed), "{host}");
            }
        }
        // Except after a timeout.
        assert!(!resolvers.validate.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn validates_each_name_once() {
        let (zone, trust_anchor) = signed_zone();
        let (resolvers, queries) = resolvers(zone, trust_anchor, false, uncached(), vec![]).await;
        let resolvers = Arc::new(resolvers);
        let validating_queries_after = async |host| {
            assert_eq!(lookup(&resolvers, host).await.unwrap(), ips(2));
            // Let the background validation finish.
            tokio::time::sleep(Duration::from_millis(200)).await;
            queries.dnssec_ok.load(Ordering::Relaxed)
        };

        let first = validating_queries_after("bad.").await;
        assert!(first > 0);
        assert_eq!(validating_queries_after("bad.").await, first);
        assert!(resolvers.validate.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn validation_reads_hosts_for_every_search_name() {
        let (zone, trust_anchor) = signed_zone();
        let (mut resolvers, _) =
            resolvers(zone, trust_anchor, false, uncached(), vec![name("corp.")]).await;
        let mut hosts = Hosts::default();
        hosts
            .read_hosts_conf("192.0.2.9 mirror\n".as_bytes())
            .unwrap();
        let hosts = Arc::new(hosts);
        resolvers.validating.set_hosts(hosts.clone());
        resolvers.plain.set_hosts(hosts);

        // `mirror.corp.` is proven absent, then `mirror.` comes from the hosts file.
        assert!(resolvers.check("mirror").await);
        let resolvers = Arc::new(resolvers);
        let from_hosts: Vec<IpAddr> = vec![ip(9).into()];
        assert_eq!(lookup(&resolvers, "mirror").await.unwrap(), from_hosts);
        // `intra.corp.` is unsigned.
        assert_eq!(lookup(&resolvers, "intra").await.unwrap(), ips(10));
    }
}
