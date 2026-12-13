use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(windows)]
use std::io;

#[cfg(windows)]
use hickory_resolver::config::ConnectionConfig;
use hickory_resolver::{
    TokioResolver as TokioAsyncResolver,
    config::{
        CLOUDFLARE, GOOGLE, LookupIpStrategy, NameServerConfig, ResolverConfig, ResolverOpts,
        ServerGroup,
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
use tokio::time::timeout;
use tracing::{debug, instrument, warn};

#[cfg(windows)]
use netdev::Interface;

use super::HickoryDnsError;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Default, Clone)]
pub struct TrustDnsResolver(Arc<OnceCell<Resolvers>>);

/// Lax DNSSEC: every lookup is validated first, and one that fails validation for any reason
/// is resolved again without it, so names that cannot be validated (intranet names, broken
/// zones, timeouts while fetching the chain) keep working. An answer proven bogus while the
/// nameservers serve DNSSEC is warned about once per name.
///
/// Nameservers that serve no DNSSEC records at all (WSL's DNS proxy, some routers) fail
/// every validation; once a probe finds that, or validation takes too long, lookups skip
/// validation for the rest of the run, like systemd-resolved's `DNSSEC=allow-downgrade`.
#[derive(Debug)]
struct Resolvers {
    validating: TokioAsyncResolver,
    plain: TokioAsyncResolver,
    /// Whether the nameservers serve DNSSEC records, probed on the first bogus answer.
    serves_dnssec: tokio::sync::OnceCell<bool>,
    /// Names whose answers were proven bogus, resolved without validation from then on.
    bogus_names: Mutex<HashSet<Box<str>>>,
}

/// Validation plus the probe may take this long before validation is skipped for the run,
/// e.g. behind a middlebox that drops queries with the DNSSEC OK bit.
const VALIDATION_DEADLINE: Duration = Duration::from_secs(2);

impl Resolvers {
    fn new(
        config: ResolverConfig,
        mut opts: ResolverOpts,
        trust_anchor: Arc<TrustAnchors>,
    ) -> Result<Self, BoxError> {
        opts.ip_strategy = LookupIpStrategy::Ipv6AndIpv4;

        let builder = |config| {
            let mut builder = TokioAsyncResolver::builder_with_config(config, Default::default());
            *builder.options_mut() = opts.clone();
            builder
        };

        Ok(Self {
            // Setting a trust anchor turns validation on.
            validating: builder(config.clone())
                .with_trust_anchor(trust_anchor)
                .build()?,
            plain: builder(config).build()?,
            serves_dnssec: Default::default(),
            bogus_names: Default::default(),
        })
    }

    async fn lookup_ip(&self, name: &str) -> Result<LookupIp, NetError> {
        if self.serves_dnssec.get() != Some(&false)
            && !self.bogus_names.lock().unwrap().contains(name)
        {
            match timeout(VALIDATION_DEADLINE, self.validated_lookup_ip(name)).await {
                Ok(Some(lookup)) => return Ok(lookup),
                Ok(None) => (),
                Err(_) => {
                    debug!("DNSSEC validation timed out, resolving without DNSSEC validation");
                    // Fails only if the probe is running or done, which then decides.
                    let _ = self.serves_dnssec.set(false);
                }
            }
        }
        self.plain.lookup_ip(name).await
    }

    /// Returns `None` when `name` has to be resolved again without validation.
    async fn validated_lookup_ip(&self, name: &str) -> Option<LookupIp> {
        match self.validating.lookup_ip(name).await {
            Ok(lookup) => return Some(lookup),
            Err(NetError::Dns(DnsError::DnssecBogus)) => {
                if *self.serves_dnssec.get_or_init(|| self.probe_dnssec()).await
                    && self.bogus_names.lock().unwrap().insert(name.into())
                {
                    warn!(
                        "DNSSEC validation failed for {name}, resolving it without validation \
                        (`--dns system` skips validation)"
                    );
                }
            }
            Err(err) => {
                debug!("Resolving {name} again without DNSSEC validation: {err}");
                if matches!(err, NetError::Timeout) {
                    // Like a middlebox dropping queries with the DNSSEC OK bit.
                    let _ = self.serves_dnssec.set(false);
                }
            }
        }
        None
    }

    /// The root zone is signed, so validating its NS RRset succeeds iff the nameservers
    /// pass DNSSEC records through.
    async fn probe_dnssec(&self) -> bool {
        match self
            .validating
            .lookup(DnsName::root(), RecordType::NS)
            .await
        {
            Ok(_) => true,
            Err(err) => {
                debug!(
                    "DNS server does not serve DNSSEC records ({err}), \
                    resolving without DNSSEC validation"
                );
                false
            }
        }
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

/// Encrypted public DNS (Cloudflare then Google), used as a last resort when no usable
/// system nameserver can be obtained.
fn public_dns_configs() -> (ResolverConfig, ResolverOpts) {
    let mut config = ResolverConfig::default();
    let mut opts = ResolverOpts::default();

    let dns_providers = [CLOUDFLARE, GOOGLE];
    // Order for reachability, not raw speed: hickory queries servers in config order
    // (two at a time) until it has RTT statistics, so the cold-start order decides what
    // is attempted first. Lead with the TCP-based encrypted transports (DoT then DoH),
    // which traverse UDP-blocking / restrictive networks where DoQ and DoH3 (UDP-based)
    // silently stall. Keep plain unencrypted DNS as the universal last resort.
    dns_providers
        .iter()
        .flat_map(ServerGroup::tls)
        .chain(dns_providers.iter().flat_map(ServerGroup::https))
        // UDP-based encrypted transports: faster when reachable, often firewalled.
        .chain(dns_providers.iter().flat_map(ServerGroup::quic))
        .chain(dns_providers.iter().flat_map(ServerGroup::h3))
        // Last resort: plain, unencrypted DNS.
        .chain(dns_providers.iter().flat_map(ServerGroup::udp_and_tcp))
        .for_each(|name_server| config.add_name_server(name_server));

    opts.timeout = Duration::from_millis(750);

    (config, opts)
}

#[cfg(windows)]
fn get_system_configs() -> (ResolverConfig, ResolverOpts) {
    system_conf::read_system_conf().unwrap_or_else(|err| {
        debug!(
            "hickory-dns: failed to load system DNS configuration; \
            falling back to cloudflare and then google: {:?}",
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
        debug!("No usable system nameservers; falling back to public encrypted DNS");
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
        debug!("No usable system nameservers; falling back to public encrypted DNS");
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
        config.add_name_server(NameServerConfig::new(
            addr,
            true,
            vec![
                ConnectionConfig::quic(Arc::from(addr.to_string())),
                ConnectionConfig::tls(Arc::from(addr.to_string())),
                ConnectionConfig::udp(),
                ConnectionConfig::tcp(),
            ],
        ));
    });

    opts.timeout = Duration::from_millis(750);

    Ok((config, opts))
}

#[instrument]
fn new_resolver() -> Result<Resolvers, BoxError> {
    let (config, opts) = get_configs()?;

    debug!("Resolver configuration complete");

    Resolvers::new(config, opts, Default::default())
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

    /// The cold-resolver query order is the config order (hickory defaults to
    /// `QueryStatistics` ordering, which with no statistics yet preserves insertion
    /// order, and queries `num_concurrent_reqs == 2` servers at a time). The public-DNS
    /// fallback must therefore lead with the encrypted transports most likely to
    /// traverse restrictive/UDP-blocking networks (TCP-based DoT/DoH) before the
    /// UDP-based ones (DoQ/DoH3), and keep plain unencrypted DNS as the last resort.
    #[test]
    fn public_dns_fallback_orders_transports_for_reachability() {
        use hickory_resolver::config::ProtocolConfig;

        fn tier(p: &ProtocolConfig) -> u8 {
            match p {
                ProtocolConfig::Tls { .. } => 0,                // DoT  — TCP/853
                ProtocolConfig::Https { .. } => 1,              // DoH  — TCP/443
                ProtocolConfig::Quic { .. } => 2,               // DoQ  — UDP/853
                ProtocolConfig::H3 { .. } => 3,                 // DoH3 — UDP/443
                ProtocolConfig::Udp | ProtocolConfig::Tcp => 4, // plain, unencrypted
            }
        }

        let (config, opts) = super::public_dns_configs();
        let tiers: Vec<u8> = config
            .name_servers()
            .iter()
            .map(|ns| tier(&ns.connections[0].protocol))
            .collect();

        assert!(!tiers.is_empty());
        assert!(
            tiers.windows(2).all(|w| w[0] <= w[1]),
            "transport tiers not non-decreasing: {tiers:?}"
        );
        assert_eq!(
            tiers.first(),
            Some(&0),
            "DoT (TCP/853) should be tried first"
        );
        assert_eq!(
            tiers.last(),
            Some(&4),
            "plain unencrypted DNS should be last"
        );
        assert!(
            opts.timeout <= Duration::from_millis(750),
            "fallback per-query timeout should stay aggressive so blocked transports fail fast"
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
        time::Duration,
    };

    use hickory_resolver::{
        config::{NameServerConfig, ResolverConfig, ResolverOpts},
        proto::{
            dnssec::{
                DnssecSigner, Proof, SigningKey, TrustAnchors,
                crypto::Ed25519SigningKey,
                rdata::{DNSKEY, DNSSECRData, RRSIG},
            },
            op::{Message, ResponseCode},
            rr::{DNSClass, Name, RData, Record, RecordSet, RecordType, rdata},
        },
    };
    use tokio::net::UdpSocket;

    use super::Resolvers;

    type Zone = HashMap<(Name, RecordType), Vec<Record>>;

    /// Serves `zone` over UDP on 127.0.0.1: SERVFAIL for `servfail.`, NOERROR with no
    /// records for anything else not in `zone`. With `drop_dnssec_ok`, queries with the
    /// DNSSEC OK bit get no answer. Counts the queries it gets.
    async fn resolvers(
        zone: Zone,
        trust_anchor: TrustAnchors,
        drop_dnssec_ok: bool,
        opts: ResolverOpts,
    ) -> (Resolvers, Arc<AtomicUsize>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut name_server = NameServerConfig::udp(Ipv4Addr::LOCALHOST.into());
        name_server.connections[0].port = socket.local_addr().unwrap().port();
        let queries = Arc::new(AtomicUsize::new(0));
        let counter = queries.clone();
        tokio::spawn(async move {
            let mut buf = [0; 4096];
            loop {
                let (len, peer) = socket.recv_from(&mut buf).await.unwrap();
                counter.fetch_add(1, Ordering::Relaxed);
                let mut msg = Message::from_vec(&buf[..len]).unwrap().into_response();
                if drop_dnssec_ok && msg.edns.as_ref().is_some_and(|edns| edns.flags().dnssec_ok) {
                    continue;
                }
                msg.metadata.recursion_available = true;
                let query = &msg.queries[0];
                if *query.name() == name("servfail.") {
                    msg.metadata.response_code = ResponseCode::ServFail;
                }
                let key = (query.name().clone(), query.query_type());
                msg.answers = zone.get(&key).cloned().unwrap_or_default();
                socket.send_to(&msg.to_vec().unwrap(), peer).await.unwrap();
            }
        });

        let config = ResolverConfig::from_parts(None, vec![], vec![name_server]);
        let resolvers = Resolvers::new(config, opts, Arc::new(trust_anchor)).unwrap();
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

    fn host_records(host: &str, v4: Ipv4Addr) -> [Record; 2] {
        [
            Record::from_rdata(name(host), 300, RData::A(v4.into())),
            Record::from_rdata(name(host), 300, RData::AAAA(v4.to_ipv6_mapped().into())),
        ]
    }

    fn root_ns() -> Record {
        Record::from_rdata(Name::root(), 300, RData::NS(rdata::NS(name("ns."))))
    }

    /// Resolves `host`, returning its IPv4 addresses and whether they were proven secure.
    async fn lookup(resolvers: &Resolvers, host: &str) -> Result<(Vec<IpAddr>, bool), String> {
        let lookup = resolvers
            .lookup_ip(host)
            .await
            .map_err(|err| err.to_string())?;
        let secure = lookup
            .as_lookup()
            .answers()
            .iter()
            .all(|record| record.proof == Proof::Secure);
        let ips = lookup.iter().filter(IpAddr::is_ipv4).collect();
        Ok((ips, secure))
    }

    /// Like WSL: records are served, signatures are not.
    fn unsigned_zone() -> Zone {
        let mut zone = Zone::new();
        let records = [root_ns()]
            .into_iter()
            .chain(host_records("host.", Ipv4Addr::new(192, 0, 2, 1)))
            .chain(host_records("other.", Ipv4Addr::new(192, 0, 2, 2)));
        for record in records {
            zone.insert((record.name.clone(), record.record_type()), vec![record]);
        }
        zone
    }

    /// Resolves `host.` then `other.`, which must skip validation: one A and one AAAA query.
    async fn assert_downgraded(resolvers: &Resolvers, queries: &AtomicUsize) {
        let ips = lookup(resolvers, "host.").await.unwrap();
        assert_eq!(ips, (vec![Ipv4Addr::new(192, 0, 2, 1).into()], false));
        assert_eq!(resolvers.serves_dnssec.get(), Some(&false));

        let before = queries.load(Ordering::Relaxed);
        let ips = lookup(resolvers, "other.").await.unwrap();
        assert_eq!(ips, (vec![Ipv4Addr::new(192, 0, 2, 2).into()], false));
        assert_eq!(queries.load(Ordering::Relaxed) - before, 2);
    }

    #[tokio::test]
    async fn downgrades_without_dnssec_records() {
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), false, uncached()).await;
        assert_downgraded(&resolvers, &queries).await;
    }

    #[tokio::test]
    async fn downgrades_when_dnssec_queries_time_out() {
        let mut opts = uncached();
        opts.timeout = Duration::from_millis(100);
        opts.attempts = 1;
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts).await;
        assert_downgraded(&resolvers, &queries).await;
    }

    #[tokio::test]
    async fn downgrades_after_validation_deadline() {
        let mut opts = uncached();
        opts.timeout = super::VALIDATION_DEADLINE * 2;
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts).await;
        assert_downgraded(&resolvers, &queries).await;
    }

    /// A root zone signed with a test key: `good.` is signed, `bad.` carries a signature
    /// over a different address, `unsigned.` (like an intranet name) has no signature.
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
        let mut add = |served: Record, signed: Option<Record>| {
            let mut answers = vec![served.clone()];
            if let Some(signed) = signed {
                let mut rrset = RecordSet::new(signed.name.clone(), signed.record_type(), 0);
                rrset.insert(signed, 0);
                let rrsig = RRSIG::from_rrset(&rrset, DNSClass::IN, inception, &signer).unwrap();
                answers.push(Record::from_rdata(
                    served.name.clone(),
                    300,
                    RData::DNSSEC(DNSSECRData::RRSIG(rrsig)),
                ));
            }
            zone.insert((served.name.clone(), served.record_type()), answers);
        };

        let root_dnskey = Record::from_rdata(
            Name::root(),
            300,
            RData::DNSSEC(DNSSECRData::DNSKEY(dnskey)),
        );
        for record in [root_ns(), root_dnskey] {
            add(record.clone(), Some(record));
        }
        for record in host_records("good.", Ipv4Addr::new(192, 0, 2, 1)) {
            add(record.clone(), Some(record));
        }
        let forged = host_records("bad.", Ipv4Addr::new(192, 0, 2, 66));
        for (served, signed) in host_records("bad.", Ipv4Addr::new(192, 0, 2, 2))
            .into_iter()
            .zip(forged)
        {
            add(served, Some(signed));
        }
        for record in host_records("unsigned.", Ipv4Addr::new(192, 0, 2, 3)) {
            add(record, None);
        }

        (zone, trust_anchor)
    }

    #[tokio::test]
    async fn validates_with_dnssec_records() {
        let (zone, trust_anchor) = signed_zone();
        let (resolvers, queries) = resolvers(zone, trust_anchor, false, uncached()).await;

        let ips = lookup(&resolvers, "good.").await.unwrap();
        assert_eq!(ips, (vec![Ipv4Addr::new(192, 0, 2, 1).into()], true));
        // Other errors are tried again without validation, with no probe.
        lookup(&resolvers, "servfail.").await.unwrap_err();
        assert_eq!(resolvers.serves_dnssec.get(), None);

        // Lax: answers failing validation are resolved again without it.
        for (host, ip) in [("bad.", [192, 0, 2, 2]), ("unsigned.", [192, 0, 2, 3])] {
            let ips = lookup(&resolvers, host).await.unwrap();
            assert_eq!(ips, (vec![Ipv4Addr::from(ip).into()], false), "{host}");
        }
        assert_eq!(resolvers.serves_dnssec.get(), Some(&true));

        // A name proven bogus skips validation from then on: one A and one AAAA query.
        let before = queries.load(Ordering::Relaxed);
        let ips = lookup(&resolvers, "bad.").await.unwrap();
        assert_eq!(ips, (vec![Ipv4Addr::new(192, 0, 2, 2).into()], false));
        assert_eq!(queries.load(Ordering::Relaxed) - before, 2);

        let ips = lookup(&resolvers, "good.").await.unwrap();
        assert_eq!(ips, (vec![Ipv4Addr::new(192, 0, 2, 1).into()], true));
    }
}
