use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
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
    net::{DnsError, NetError},
    proto::{
        dnssec::TrustAnchors,
        rr::{IntoName, Name as DnsName, RecordType},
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
/// zones, timeouts while fetching the chain) keep working, and skip validation from then on.
/// An answer proven bogus while the nameservers serve DNSSEC is warned about once per name.
///
/// Nameservers that serve no DNSSEC records at all (WSL's DNS proxy, some routers) fail
/// every validation; once a probe finds that, or validation times out, lookups skip
/// validation for the rest of the run, like systemd-resolved's `DNSSEC=allow-downgrade`.
#[derive(Debug)]
struct Resolvers {
    validating: TokioAsyncResolver,
    plain: TokioAsyncResolver,
    /// Whether the nameservers serve DNSSEC records, probed on the first bogus answer.
    serves_dnssec: tokio::sync::OnceCell<bool>,
    /// Names looked up before: the FQDN they were validated as, asked directly from then on
    /// instead of walking the search list again, or `None` once they failed validation.
    ///
    /// So a search name that starts to exist mid-run is ignored, and one that exists but
    /// fails validation loses to a later one that validates, unlike without validation.
    names: Mutex<HashMap<Box<str>, Option<DnsName>>>,
}

/// Validation plus the probe may take this long before validation is skipped for the run,
/// e.g. behind a middlebox that drops queries with the DNSSEC OK bit.
const VALIDATION_DEADLINE: Duration = Duration::from_secs(2);

/// How long the validating resolver caches proven absent records.
const NEGATIVE_MIN_TTL: Duration = Duration::from_secs(60);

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

        // Setting a trust anchor turns validation on.
        let mut validating = builder(config.clone()).with_trust_anchor(trust_anchor);
        // hickory doesn't trust the TTL of a validated negative answer, so with no floor it
        // caches none, and every lookup of a single-stack name asks for the other family twice.
        validating
            .options_mut()
            .negative_min_ttl
            .get_or_insert(NEGATIVE_MIN_TTL);

        Ok(Self {
            validating: validating.build()?,
            plain: builder(config).build()?,
            serves_dnssec: Default::default(),
            names: Default::default(),
        })
    }

    async fn lookup_ip(&self, name: &str) -> Result<Vec<IpAddr>, NetError> {
        let known = self.names.lock().unwrap().get(name).cloned();
        if self.serves_dnssec.get() != Some(&false) && known != Some(None) {
            let fqdn = match known.flatten() {
                Some(fqdn) => fqdn,
                None => name.into_name()?,
            };
            match timeout(VALIDATION_DEADLINE, self.validated_lookup_ip(name, fqdn)).await {
                Ok(Some((ips, fqdn))) => {
                    self.names.lock().unwrap().insert(name.into(), Some(fqdn));
                    return Ok(ips);
                }
                Ok(None) => (),
                Err(_) => {
                    debug!("DNSSEC validation of {name} timed out, resolving it without");
                    // Fails only if the probe is running or done, which then decides.
                    let _ = self.serves_dnssec.set(false);
                }
            }
            self.names.lock().unwrap().insert(name.into(), None);
        }
        Ok(self.plain.lookup_ip(name).await?.iter().collect())
    }

    /// Looks up `name` as `fqdn`, validated, returning its addresses and the FQDN that
    /// answered, or `None` when it has to be resolved without validation.
    async fn validated_lookup_ip(
        &self,
        name: &str,
        fqdn: DnsName,
    ) -> Option<(Vec<IpAddr>, DnsName)> {
        // `lookup_ip` reports only the AAAA error of the last search name, which may hide a
        // bogus A or an earlier search name that failed validation, so no error is final.
        let lookup = match self.validating.lookup_ip(fqdn).await {
            Ok(lookup) => lookup,
            Err(err) => return self.validation_failed(name, err).await,
        };
        let ips: Vec<IpAddr> = lookup.iter().collect();
        let answered = lookup.query().name().clone();

        // hickory's `lookup_ip` silently drops an address family that fails, so ask for a
        // missing one again to tell a proven absence from a failure.
        let missing = if !ips.iter().any(IpAddr::is_ipv6) {
            RecordType::AAAA
        } else if !ips.iter().any(IpAddr::is_ipv4) {
            RecordType::A
        } else {
            return Some((ips, answered));
        };
        // Ask the name that answered, not the search list again.
        match self.validating.lookup(answered.clone(), missing).await {
            Err(err) if err.is_no_records_found() => Some((ips, answered)),
            Ok(_) => {
                debug!("{missing} records of {name} appeared, resolving it without validation");
                None
            }
            Err(err) => self.validation_failed(name, err).await,
        }
    }

    /// Always returns `None`, typed for `validated_lookup_ip`.
    async fn validation_failed(&self, name: &str, err: NetError) -> Option<(Vec<IpAddr>, DnsName)> {
        if matches!(err, NetError::Dns(DnsError::DnssecBogus)) {
            if *self.serves_dnssec.get_or_init(|| self.probe_dnssec()).await
                && self.names.lock().unwrap().insert(name.into(), None) != Some(None)
            {
                warn!(
                    "DNSSEC validation failed for {name}, resolving it without validation \
                    (`--dns system` skips validation)"
                );
            }
        } else {
            debug!("Resolving {name} again without DNSSEC validation: {err}");
            if matches!(err, NetError::Timeout) {
                // Like a middlebox dropping queries with the DNSSEC OK bit.
                let _ = self.serves_dnssec.set(false);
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

            let ips = resolver
                .lookup_ip(name.as_str())
                .await
                .map_err(HickoryDnsError::new)?;
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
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

    use super::{Resolvers, VALIDATION_DEADLINE};

    type Zone = HashMap<(Name, RecordType), Vec<Record>>;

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
                let query = msg.queries[0].clone();
                let dnssec_ok = msg.edns.as_ref().is_some_and(|edns| edns.flags().dnssec_ok);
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

    async fn lookup(resolvers: &Resolvers, host: &str) -> Result<Vec<IpAddr>, String> {
        resolvers
            .lookup_ip(host)
            .await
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

    /// Resolves `host.` then `other.`, which must skip validation: one A and one AAAA query.
    async fn assert_downgraded(resolvers: &Resolvers, queries: &AtomicUsize) {
        assert_eq!(lookup(resolvers, "host.").await.unwrap(), ips(1));
        assert_eq!(resolvers.serves_dnssec.get(), Some(&false));

        let before = queries.load(Ordering::Relaxed);
        assert_eq!(lookup(resolvers, "other.").await.unwrap(), ips(2));
        assert_eq!(queries.load(Ordering::Relaxed) - before, 2);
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
        assert_downgraded(&resolvers, &queries).await;
    }

    #[tokio::test]
    async fn downgrades_when_dnssec_queries_time_out() {
        let mut opts = uncached();
        opts.timeout = Duration::from_millis(100);
        opts.attempts = 1;
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts, vec![]).await;
        assert_downgraded(&resolvers, &queries).await;
    }

    #[tokio::test]
    async fn downgrades_after_validation_deadline() {
        let mut opts = uncached();
        opts.timeout = Duration::from_secs(10);
        let (resolvers, queries) =
            resolvers(unsigned_zone(), TrustAnchors::default(), true, opts, vec![]).await;
        let start = Instant::now();
        assert_downgraded(&resolvers, &queries).await;
        let elapsed = start.elapsed();
        assert!(elapsed >= VALIDATION_DEADLINE, "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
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
        let [a, aaaa] = host_records("mixed6.", 15);
        add(RecordType::A, a, None);
        add(RecordType::AAAA, aaaa.clone(), Some(aaaa));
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
        let (resolvers, queries) = resolvers(zone, trust_anchor, false, opts, vec![]).await;
        let queries_of = async |host| {
            let before = queries.load(Ordering::Relaxed);
            let ips = lookup(&resolvers, host).await;
            (ips, queries.load(Ordering::Relaxed) - before)
        };

        assert_eq!(lookup(&resolvers, "good.").await.unwrap(), ips(1));
        // Errors other than bogus answers are tried again without validation, with no probe.
        lookup(&resolvers, "servfail.").await.unwrap_err();
        assert_eq!(resolvers.serves_dnssec.get(), None);

        // Lax: names failing validation, in either family, are resolved again without it,
        // and skip validation from then on: one A and one AAAA query.
        for (host, last) in [
            ("bad.", 2),
            ("unsigned.", 3),
            ("mixed.", 5),
            ("mixed6.", 15),
        ] {
            assert_eq!(lookup(&resolvers, host).await.unwrap(), ips(last), "{host}");
            assert_eq!(queries_of(host).await, (Ok(ips(last)), 2), "{host}");
        }
        assert_eq!(resolvers.serves_dnssec.get(), Some(&true));

        // So does a name whose validation times out, while validation stays on.
        assert_eq!(lookup(&resolvers, "slow.").await.unwrap(), ips(4));
        assert_eq!(queries_of("slow.").await, (Ok(ips(4)), 2));
        assert_eq!(resolvers.serves_dnssec.get(), Some(&true));
    }

    #[tokio::test]
    async fn validates_single_stack_names() {
        let (zone, trust_anchor) = signed_zone();
        let (resolvers, queries) =
            resolvers(zone, trust_anchor, false, ResolverOpts::default(), vec![]).await;

        let v4: Vec<IpAddr> = vec![ip(6).into()];
        assert_eq!(lookup(&resolvers, "v4only.").await.unwrap(), v4);
        let v6: Vec<IpAddr> = vec![ip(7).to_ipv6_mapped().into()];
        assert_eq!(lookup(&resolvers, "v6only.").await.unwrap(), v6);
        assert_eq!(resolvers.serves_dnssec.get(), None);
        assert!(
            !resolvers
                .names
                .lock()
                .unwrap()
                .values()
                .any(Option::is_none)
        );

        // The proven absent AAAA is cached too.
        let before = queries.load(Ordering::Relaxed);
        assert_eq!(lookup(&resolvers, "v4only.").await.unwrap(), v4);
        assert_eq!(queries.load(Ordering::Relaxed), before);

        // A forged A next to a proven absent AAAA is not taken for an absence: hickory
        // reports only the AAAA error, so it is resolved without validation, unwarned.
        let v4: Vec<IpAddr> = vec![ip(8).into()];
        assert_eq!(lookup(&resolvers, "v4bogus.").await.unwrap(), v4);
        assert_eq!(resolvers.names.lock().unwrap()["v4bogus."], None);
    }

    #[tokio::test]
    async fn validated_lookups_read_hosts_for_every_search_name() {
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

        // `mirror.corp.` is tried first, then `mirror.` comes from the hosts file.
        let from_hosts: Vec<IpAddr> = vec![ip(9).into()];
        assert_eq!(lookup(&resolvers, "mirror").await.unwrap(), from_hosts);
        assert_eq!(resolvers.serves_dnssec.get(), None);
        assert!(
            !resolvers
                .names
                .lock()
                .unwrap()
                .values()
                .any(Option::is_none)
        );

        // `intra.corp.` fails validation, `intra.` is proven absent: still resolved.
        assert_eq!(lookup(&resolvers, "intra").await.unwrap(), ips(10));
    }

    #[tokio::test]
    async fn search_names_before_the_name_are_not_asked_again() {
        let (zone, trust_anchor) = signed_zone();
        // Like a k8s pod: `good.corp.` gets an unsigned empty answer, which is never cached.
        let (resolvers, queries) = resolvers(
            zone,
            trust_anchor,
            false,
            ResolverOpts::default(),
            vec![name("corp.")],
        )
        .await;

        let v4: Vec<IpAddr> = vec![ip(6).into()];
        for (host, ips) in [("good", ips(1)), ("v4only", v4)] {
            assert_eq!(lookup(&resolvers, host).await.unwrap(), ips);
            let before = queries.load(Ordering::Relaxed);
            assert_eq!(lookup(&resolvers, host).await.unwrap(), ips);
            assert_eq!(queries.load(Ordering::Relaxed), before, "{host}");
        }
    }

    #[tokio::test]
    async fn search_names_after_the_name_are_not_asked_again() {
        let (zone, trust_anchor) = signed_zone();
        let mut opts = uncached();
        opts.ndots = 0;
        // `v4only.lan.` gets an unsigned empty answer.
        let (resolvers, _) = resolvers(zone, trust_anchor, false, opts, vec![name("lan.")]).await;

        let v4: Vec<IpAddr> = vec![ip(6).into()];
        assert_eq!(lookup(&resolvers, "v4only").await.unwrap(), v4);
        assert!(
            !resolvers
                .names
                .lock()
                .unwrap()
                .values()
                .any(Option::is_none)
        );
    }
}
