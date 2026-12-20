use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(windows)]
use std::io;

use hickory_resolver::{
    TlsConfig, TokioResolver as TokioAsyncResolver,
    config::{
        CLOUDFLARE, ConnectionConfig, GOOGLE, LookupIpStrategy, NameServerConfig,
        OpportunisticEncryption, ResolverConfig, ResolverOpts, ServerOrderingStrategy,
    },
    lookup_ip::LookupIp,
    net::{DnsError, NetError},
    proto::{
        dnssec::TrustAnchors,
        rr::{Name as DnsName, RecordType},
    },
};

#[cfg(any(windows, target_vendor = "apple"))]
use hickory_resolver::system_conf;
use once_cell::sync::OnceCell;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tracing::{debug, instrument, warn};

#[cfg(windows)]
use netdev::Interface;

use super::HickoryDnsError;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Default, Clone)]
pub struct TrustDnsResolver(Arc<OnceCell<Nameservers>>);

/// The system nameservers, or, when none is usable, public encrypted DNS with public plain
/// DNS as fallback.
#[derive(Debug)]
struct Nameservers {
    first: Arc<Resolvers>,
    /// Asked when `first` fails with anything but "no such records".
    fallback: Option<Arc<Resolvers>>,
    /// Set once `first` times out, after which only `fallback` is asked: a blocked encrypted
    /// transport stalls each lookup for seconds.
    first_timed_out: AtomicBool,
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
    /// `opportunistic`: let hickory upgrade the nameservers to DoT/DoQ when a background
    /// probe finds them serving it (RFC 9539 opportunistic encryption). Without it hickory
    /// never tries a nameserver's encrypted transports while UDP is listed. As the RFC
    /// requires, the certificate is not verified: there is no name to verify it against.
    fn new(
        config: ResolverConfig,
        mut opts: ResolverOpts,
        trust_anchor: Arc<TrustAnchors>,
        opportunistic: bool,
    ) -> Result<Self, BoxError> {
        opts.ip_strategy = LookupIpStrategy::Ipv6AndIpv4;

        let config = if opportunistic {
            with_encrypted_transports(config)
        } else {
            config
        };
        let builder = |validate| {
            let mut builder =
                TokioAsyncResolver::builder_with_config(config.clone(), Default::default());
            if opportunistic {
                let mut tls = TlsConfig::new()?;
                tls.insecure_skip_verify();
                builder = builder
                    .with_tls_config(tls.config)
                    .with_opportunistic_encryption(OpportunisticEncryption::Enabled {
                        config: Default::default(),
                    });
            }
            let builder_opts = builder.options_mut();
            *builder_opts = opts.clone();
            builder_opts.validate = validate;
            Ok::<_, BoxError>(builder)
        };

        Ok(Self {
            validating: builder(true)?.with_trust_anchor(trust_anchor).build()?,
            plain: builder(false)?.build()?,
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

impl Nameservers {
    async fn lookup_ip(&self, name: &str) -> Result<LookupIp, NetError> {
        let Some(fallback) = &self.fallback else {
            return self.first.lookup_ip(name).await;
        };
        if !self.first_timed_out.load(Ordering::Relaxed) {
            match self.first.lookup_ip(name).await {
                Err(err) if !err.is_no_records_found() => {
                    debug!(
                        "Encrypted DNS lookup of {name} failed ({err}), retrying with plain DNS"
                    );
                    if matches!(err, NetError::Timeout) {
                        debug!("Skipping encrypted DNS for the rest of the run");
                        self.first_timed_out.store(true, Ordering::Relaxed);
                    }
                }
                res => return res,
            }
        }
        fallback.lookup_ip(name).await
    }
}

impl Resolve for TrustDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            let resolver = resolver
                .0
                .get_or_try_init(new_resolver)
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

/// Public DNS (Cloudflare and Google), used when no usable system nameserver is found:
/// DoT and DoH if `encrypted`, plain UDP/TCP otherwise. Plain DNS is a separate fallback
/// rather than the end of the encrypted list: hickory gives up on a list once its timeout
/// passes, so where encrypted servers get no answer it would never reach plain ones.
///
/// No DoQ (neither provider serves it) and no DoH3: hickory 0.26 waits 5 s for a QUIC
/// handshake whatever the timeout, so where UDP 443 is blocked DoH3 stalls lookups.
fn public_dns_configs(encrypted: bool) -> (ResolverConfig, ResolverOpts) {
    let mut config = ResolverConfig::default();
    let mut opts = ResolverOpts::default();
    opts.timeout = Duration::from_millis(750);

    if encrypted {
        // Asked four at a time, one address of each provider per batch, so the first batch
        // has DoT and DoH of both: where packets are dropped only that batch is asked
        // before the timeout, so it must cover a network that blocks port 853 or 443 or
        // one of the providers. Each lookup thus goes to four servers.
        //
        // TODO(hickory 0.27): add DoH3 (`provider.h3()`) back to each batch, with
        // `num_concurrent_reqs = 6` (six servers per lookup; extend the zip and the test),
        // and set `NetworkConfig::connect_timeout` to
        // `opts.timeout`: it bounds the DoH, DoQ and DoH3 connects that wait 5 s in 0.26,
        // and keeps DoT's TCP connect at the timeout (the 0.27 default is 2 s). DoQ only
        // once a listed provider serves it.
        CLOUDFLARE
            .tls()
            .zip(CLOUDFLARE.https())
            .zip(GOOGLE.tls().zip(GOOGLE.https()))
            .flat_map(|((a, b), (c, d))| [a, b, c, d])
            .for_each(|name_server| config.add_name_server(name_server));
        opts.server_ordering_strategy = ServerOrderingStrategy::UserProvidedOrder;
        opts.num_concurrent_reqs = 4;
        // One try: a DoH connect or a TLS handshake that gets no answer waits 5 s whatever
        // the timeout, and plain DNS is the retry.
        opts.attempts = 0;
    } else {
        [CLOUDFLARE, GOOGLE]
            .iter()
            .flat_map(|provider| provider.udp_and_tcp())
            .for_each(|name_server| config.add_name_server(name_server));
    }

    (config, opts)
}

/// Adds DoT (and DoQ) to the nameservers that list no encrypted transport, for opportunistic
/// encryption. hickory names them by IP, as RFC 9539 does, and only ever probes the first
/// encrypted transport listed, so DoT, which more resolvers serve, is the one used; DoQ is
/// only listed to match hickory's `NameServerConfig::opportunistic_encryption`.
fn with_encrypted_transports(config: ResolverConfig) -> ResolverConfig {
    let (domain, search, mut name_servers) = config.into_parts();
    for name_server in &mut name_servers {
        let encrypted =
            |connection: &ConnectionConfig| connection.protocol.to_protocol().is_encrypted();
        if !name_server.connections.iter().any(encrypted) {
            let ip: Arc<str> = Arc::from(name_server.ip.to_string());
            name_server
                .connections
                .push(ConnectionConfig::tls(ip.clone()));
            name_server.connections.push(ConnectionConfig::quic(ip));
        }
    }
    ResolverConfig::from_parts(domain, search, name_servers)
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
        .map(|ip| NameServerConfig::opportunistic_encryption(ip.into()))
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
/// `/etc/resolv.conf` mirror before falling back to public encrypted DNS.
/// See https://github.com/hickory-dns/hickory-dns/issues/3713.
#[cfg(target_vendor = "apple")]
fn get_configs() -> Result<Option<(ResolverConfig, ResolverOpts)>, BoxError> {
    debug!("Using system DNS resolver configuration");
    if let Ok(configs) = system_conf::read_system_conf() {
        return Ok(Some(configs));
    }

    debug!(
        "hickory-dns: failed to load system DNS configuration; \
        attempting to salvage parseable nameservers from /etc/resolv.conf"
    );
    Ok(read_system_configs())
}

/// On non-apple unix, hickory's `read_system_conf` (`unix.rs`) reads the same
/// `/etc/resolv.conf` our parser does, but via `resolv_conf`'s fail-fast `parse` and an
/// `ip.into()` that silently drops IPv6 zone ids. Our parser reads that file directly,
/// tolerates malformed lines, and keeps usable nameservers a scoped entry would otherwise
/// discard, so it is the sole primary path here with no hickory call to fall back from.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn get_configs() -> Result<Option<(ResolverConfig, ResolverOpts)>, BoxError> {
    debug!("Using system DNS resolver configuration");
    Ok(read_system_configs())
}

#[cfg(windows)]
fn get_configs() -> Result<Option<(ResolverConfig, ResolverOpts)>, BoxError> {
    debug!("Using custom DNS resolver configuration");
    let interface = get_default_interface()?;

    if interface.dns_servers.is_empty() {
        warn!("No DNS servers found on default interface; falling back to system DNS config");

        return Ok(system_conf::read_system_conf()
            .inspect_err(|err| {
                debug!("hickory-dns: failed to load system DNS configuration: {err:?}")
            })
            .ok());
    }

    let mut config = ResolverConfig::default();
    let mut opts = ResolverOpts::default();

    interface.dns_servers.into_iter().for_each(|addr| {
        tracing::trace!("Adding DNS server: {}", addr);
        // `with_encrypted_transports` adds DoT for opportunistic encryption.
        config.add_name_server(NameServerConfig::udp_and_tcp(addr));
    });

    opts.timeout = Duration::from_millis(750);

    Ok(Some((config, opts)))
}

#[instrument]
fn new_resolver() -> Result<Nameservers, BoxError> {
    let resolvers = |(config, opts), opportunistic| {
        Resolvers::new(config, opts, Default::default(), opportunistic).map(Arc::new)
    };
    let nameservers = match get_configs()? {
        Some(configs) => Nameservers {
            first: resolvers(configs, true)?,
            fallback: None,
            first_timed_out: AtomicBool::new(false),
        },
        None => {
            debug!("No usable system nameservers; using public encrypted DNS, then plain DNS");
            Nameservers {
                first: resolvers(public_dns_configs(true), false)?,
                fallback: Some(resolvers(public_dns_configs(false), false)?),
                first_timed_out: AtomicBool::new(false),
            }
        }
    };

    debug!("Resolver configuration complete");

    Ok(nameservers)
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

    #[test]
    fn salvaged_nameservers_use_opportunistic_encryption() {
        use hickory_resolver::config::NameServerConfig;
        use std::net::IpAddr;

        let (config, _) = configs("nameserver 8.8.8.8\n").expect("should produce config");
        let nameserver = config
            .name_servers()
            .first()
            .expect("should contain a nameserver");
        let expected =
            NameServerConfig::opportunistic_encryption("8.8.8.8".parse::<IpAddr>().unwrap());

        let protocols: Vec<String> = nameserver
            .connections
            .iter()
            .map(|connection| format!("{:?}", connection.protocol))
            .collect();
        let expected_protocols: Vec<String> = expected
            .connections
            .iter()
            .map(|connection| format!("{:?}", connection.protocol))
            .collect();

        assert_eq!(protocols, expected_protocols);
    }

    /// Public DNS is split into an encrypted resolver and a plain fallback, because
    /// hickory does not keep the listed order.
    #[test]
    fn public_dns_encrypted_and_plain_are_separate() {
        let encrypted = |encrypted| {
            super::public_dns_configs(encrypted)
                .0
                .name_servers()
                .iter()
                .flat_map(|ns| &ns.connections)
                .map(|connection| connection.protocol.to_protocol().is_encrypted())
                .collect::<Vec<_>>()
        };
        assert!(encrypted(true).iter().all(|&encrypted| encrypted));
        assert!(encrypted(false).iter().all(|&encrypted| !encrypted));
    }

    /// The first batch asked has DoT and DoH of both providers over IPv4.
    #[test]
    fn public_encrypted_dns_asks_dot_and_doh_of_both_providers() {
        let (config, opts) = super::public_dns_configs(true);
        assert_eq!(
            opts.server_ordering_strategy,
            super::ServerOrderingStrategy::UserProvidedOrder
        );
        assert_eq!(opts.num_concurrent_reqs, 4);
        assert_eq!(opts.attempts, 0);

        let mut servers: Vec<String> = config
            .name_servers()
            .iter()
            .map(|ns| format!("{} {:?}", ns.ip, ns.connections[0].protocol.to_protocol()))
            .collect();
        assert_eq!(servers.len(), 16, "{servers:?}");
        servers[..4].sort();
        assert_eq!(
            servers[..4],
            [
                "1.1.1.1 Https",
                "1.1.1.1 Tls",
                "8.8.8.8 Https",
                "8.8.8.8 Tls"
            ]
        );
    }

    /// Tls must come before Quic: hickory only probes the first encrypted transport.
    #[test]
    fn system_nameservers_get_encrypted_transports() {
        let config = hickory_resolver::config::ResolverConfig::from_name_servers(vec![
            hickory_resolver::config::NameServerConfig::udp_and_tcp("192.0.2.1".parse().unwrap()),
            hickory_resolver::config::NameServerConfig::opportunistic_encryption(
                "192.0.2.2".parse().unwrap(),
            ),
        ]);
        let protocols: Vec<Vec<String>> = super::with_encrypted_transports(config)
            .name_servers()
            .iter()
            .map(|ns| {
                ns.connections
                    .iter()
                    .map(|c| format!("{:?}", c.protocol.to_protocol()))
                    .collect()
            })
            .collect();
        assert_eq!(
            protocols,
            [["Udp", "Tcp", "Tls", "Quic"], ["Udp", "Tcp", "Tls", "Quic"]]
        );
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
    use tokio::net::{TcpListener, UdpSocket};

    use super::{Nameservers, Resolvers};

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
        let resolvers = Resolvers::new(config, opts, Arc::new(trust_anchor), false).unwrap();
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

    async fn unsigned_resolvers() -> (Arc<Resolvers>, Arc<Queries>) {
        let (resolvers, queries) = resolvers(
            unsigned_zone(),
            TrustAnchors::default(),
            false,
            uncached(),
            vec![],
        )
        .await;
        (Arc::new(resolvers), queries)
    }

    #[tokio::test]
    async fn falls_back_when_encrypted_dns_fails() {
        // Nothing listens on this port any more.
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut dot = NameServerConfig::tls(Ipv4Addr::LOCALHOST.into(), "localhost".into());
        dot.connections[0].port = port;
        let first = Resolvers::new(
            ResolverConfig::from_name_servers(vec![dot]),
            uncached(),
            Default::default(),
            false,
        )
        .unwrap();
        let (fallback, _) = unsigned_resolvers().await;
        let nameservers = Nameservers {
            first: Arc::new(first),
            fallback: Some(fallback),
            first_timed_out: Default::default(),
        };
        let found = nameservers.lookup_ip("host.").await.unwrap();
        assert_eq!(found.iter().collect::<Vec<_>>(), ips(1));
        // Only a timeout skips encrypted DNS for the rest of the run.
        assert!(!nameservers.first_timed_out.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn skips_encrypted_dns_after_a_timeout() {
        // Never answers.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut name_server = NameServerConfig::udp(Ipv4Addr::LOCALHOST.into());
        name_server.connections[0].port = silent.local_addr().unwrap().port();
        let mut opts = uncached();
        opts.timeout = Duration::from_millis(200);
        opts.attempts = 0;
        let first = Resolvers::new(
            ResolverConfig::from_name_servers(vec![name_server]),
            opts,
            Default::default(),
            false,
        )
        .unwrap();
        let (fallback, _) = unsigned_resolvers().await;
        let nameservers = Nameservers {
            first: Arc::new(first),
            fallback: Some(fallback),
            first_timed_out: Default::default(),
        };
        nameservers.lookup_ip("host.").await.unwrap();
        assert!(nameservers.first_timed_out.load(Ordering::Relaxed));

        let start = Instant::now();
        nameservers.lookup_ip("other.").await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn no_fallback_when_there_are_no_records() {
        let (first, _) = unsigned_resolvers().await;
        let (fallback, fallback_queries) = unsigned_resolvers().await;
        let nameservers = Nameservers {
            first,
            fallback: Some(fallback),
            first_timed_out: Default::default(),
        };
        let err = nameservers.lookup_ip("missing.").await.unwrap_err();
        assert!(err.is_no_records_found(), "{err}");
        assert_eq!(fallback_queries.all.load(Ordering::Relaxed), 0);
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
