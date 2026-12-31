//! Cargo's `.cargo/config.toml`
//!
//! This manifest is used by Cargo to load configurations stored by users.
//!
//! Binstall reads from them to be compatible with `cargo-install`'s behavior.

use std::{
    collections::{BTreeMap, HashSet, VecDeque, btree_map::Entry as BTreeMapEntry},
    fs::File,
    io, mem,
    path::{Path, PathBuf},
};

use binstalk_types::{
    errors::{Result, ResultExt, bail},
    fs::Fs,
    message,
};
use compact_str::CompactString;
use normalize_path::NormalizePath;
use serde::{Deserialize, Deserializer};

/// Merge a lower-precedence config into `self`.
///
/// Values already present in `self` always win; `other` only fills in what is
/// missing. Impls destructure `other` exhaustively so adding a field without
/// deciding how it merges is a compile error.
trait Merge {
    fn merge(&mut self, other: Self);
}

fn overwrite_none<T>(left: &mut Option<T>, right: Option<T>) {
    if left.is_none() {
        *left = right;
    }
}

fn merge_option<T: Merge>(left: &mut Option<T>, right: Option<T>) {
    match (left.as_mut(), right) {
        (None, right) => *left = right,
        (Some(_), None) => (),
        (Some(left), Some(right)) => left.merge(right),
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Install {
    /// `cargo install` destination directory
    pub root: Option<PathBuf>,
}

impl Merge for Install {
    fn merge(&mut self, other: Self) {
        let Self { root } = other;
        overwrite_none(&mut self.root, root);
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Http {
    /// HTTP proxy in libcurl format: "host:port"
    ///
    /// env: CARGO_HTTP_PROXY or HTTPS_PROXY or https_proxy or http_proxy
    pub proxy: Option<CompactString>,
    /// timeout for each HTTP request, in seconds
    ///
    /// env: CARGO_HTTP_TIMEOUT or HTTP_TIMEOUT
    pub timeout: Option<u64>,
    /// path to Certificate Authority (CA) bundle
    ///
    /// env: CARGO_HTTP_CAINFO
    pub cainfo: Option<PathBuf>,
    /// The minimum TLS version, e.g. `tlsv1.2` or `default`
    ///
    /// env: CARGO_HTTP_SSL_VERSION
    #[serde(default, rename = "ssl-version", deserialize_with = "min_ssl_version")]
    pub min_ssl_version: Option<CompactString>,
}

impl Merge for Http {
    fn merge(&mut self, other: Self) {
        let Self {
            proxy,
            timeout,
            cainfo,
            min_ssl_version,
        } = other;
        overwrite_none(&mut self.proxy, proxy);
        overwrite_none(&mut self.timeout, timeout);
        overwrite_none(&mut self.cainfo, cainfo);
        overwrite_none(&mut self.min_ssl_version, min_ssl_version);
    }
}

/// `ssl-version` is either a version, which is the minimum, or a table.
fn min_ssl_version<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CompactString>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SslVersion {
        Min(CompactString),
        Range { min: Option<CompactString> },
    }

    SslVersion::deserialize(deserializer).map(|version| match version {
        SslVersion::Min(min) => Some(min),
        SslVersion::Range { min } => min,
    })
}

#[derive(Clone, Debug, Deserialize)]
pub struct Net {
    /// how many times to retry a request that failed with a network error
    ///
    /// env: CARGO_NET_RETRY
    pub retry: Option<u32>,
}

impl Merge for Net {
    fn merge(&mut self, other: Self) {
        let Self { retry } = other;
        overwrite_none(&mut self.retry, retry);
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Build {
    /// number of parallel jobs
    ///
    /// env: CARGO_BUILD_JOBS
    pub jobs: Option<Jobs>,
}

impl Merge for Build {
    fn merge(&mut self, other: Self) {
        let Self { jobs } = other;
        overwrite_none(&mut self.jobs, jobs);
    }
}

#[derive(Clone, Eq, PartialEq, Debug, Deserialize)]
#[serde(untagged)]
pub enum Jobs {
    /// A negative number is added to the number of CPUs.
    Number(i32),
    /// Cargo only accepts `default`, the number of CPUs.
    String(CompactString),
}

#[derive(Eq, PartialEq, Debug, Deserialize)]
#[serde(untagged)]
pub enum Env {
    Value(CompactString),
    WithOptions {
        value: CompactString,
        force: Option<bool>,
        relative: Option<bool>,
    },
}

#[derive(Debug, Deserialize)]
pub struct Registry {
    pub index: Option<CompactString>,
    #[serde(rename = "replace-with")]
    pub replace_with: Option<CompactString>,
    #[serde(rename = "credential-provider")]
    pub credential_provider: Option<CredentialProvider>,
}

#[derive(Debug, Deserialize)]
pub struct Source {
    #[serde(rename = "replace-with")]
    pub replace_with: Option<CompactString>,
    pub registry: Option<CompactString>,
}

impl Merge for Source {
    fn merge(&mut self, other: Self) {
        let Self {
            replace_with,
            registry,
        } = other;
        overwrite_none(&mut self.replace_with, replace_with);
        overwrite_none(&mut self.registry, registry);
    }
}

impl Merge for Registry {
    fn merge(&mut self, other: Self) {
        let Self {
            index,
            replace_with,
            credential_provider,
        } = other;
        overwrite_none(&mut self.index, index);
        overwrite_none(&mut self.replace_with, replace_with);
        overwrite_none(&mut self.credential_provider, credential_provider);
    }
}

type GlobalCredentialProviders = Option<VecDeque<CompactString>>;
fn merge_global_credential_providers(
    left: &mut GlobalCredentialProviders,
    right: GlobalCredentialProviders,
) {
    match (left.as_mut(), right) {
        (None, right) => *left = right,
        (Some(_), None) => (),
        (Some(left), Some(right)) => {
            left.reserve(right.len());
            for provider in right.into_iter().rev() {
                left.push_front(provider);
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DefaultRegistry {
    pub default: Option<CompactString>,
    #[serde(rename = "credential-provider")]
    pub credential_provider: Option<CredentialProvider>,
    #[serde(rename = "global-credential-providers")]
    pub global_credential_providers: GlobalCredentialProviders,
}

impl Merge for DefaultRegistry {
    fn merge(&mut self, other: Self) {
        let Self {
            default,
            credential_provider,
            global_credential_providers,
        } = other;
        overwrite_none(&mut self.default, default);
        overwrite_none(&mut self.credential_provider, credential_provider);
        merge_global_credential_providers(
            &mut self.global_credential_providers,
            global_credential_providers,
        );
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum CredentialProvider {
    String(CompactString),
    Array(Vec<CompactString>),
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub enum IncludedConfig {
    Path(PathBuf),
    Extended {
        path: PathBuf,
        #[serde(default)]
        optional: bool,
    },
}

impl IncludedConfig {
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(path) => path,
            Self::Extended { path, .. } => path,
        }
    }

    fn path_mut(&mut self) -> &mut PathBuf {
        match self {
            Self::Path(path) => path,
            Self::Extended { path, .. } => path,
        }
    }

    pub fn optional(&self) -> bool {
        match self {
            Self::Path(..) => false,
            Self::Extended { optional, .. } => *optional,
        }
    }

    /// The file and its canonicalized path.
    fn open(&self, fs: &dyn Fs) -> Result<Option<(File, PathBuf)>> {
        let file = fs
            .canonicalize(self.path())
            .and_then(|path| Ok((fs.open(&path)?, path)));

        match file {
            Err(err) if err.kind() == io::ErrorKind::NotFound && self.optional() => Ok(None),
            res => res.map(Some).or_raise_msg(format_args!(
                "Failed to open the included config {}",
                self.path().display()
            )),
        }
    }
}

fn merge_btreemap<K: Ord, V>(left: &mut BTreeMap<K, V>, right: BTreeMap<K, V>) {
    for (k, v) in right.into_iter() {
        left.entry(k).or_insert(v);
    }
}

fn merge_btreemap_recursive<K: Ord, V: Merge>(left: &mut BTreeMap<K, V>, right: BTreeMap<K, V>) {
    for (k, v) in right.into_iter() {
        match left.entry(k) {
            BTreeMapEntry::Vacant(entry) => {
                entry.insert(v);
            }
            BTreeMapEntry::Occupied(entry) => entry.into_mut().merge(v),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[non_exhaustive]
pub struct Config {
    pub install: Option<Install>,
    pub http: Option<Http>,
    pub net: Option<Net>,
    pub build: Option<Build>,
    #[serde(default)]
    pub env: BTreeMap<CompactString, Env>,
    #[serde(default)]
    pub registries: BTreeMap<CompactString, Registry>,
    #[serde(default)]
    pub source: BTreeMap<CompactString, Source>,
    pub registry: Option<DefaultRegistry>,
    #[serde(default)]
    pub include: Vec<IncludedConfig>,
    #[serde(default, rename = "credential-alias")]
    pub credential_alias: BTreeMap<CompactString, CredentialProvider>,
}

impl Config {
    /// Merge `other` into `self`; values already in `self` take precedence.
    ///
    /// `other.include` is ignored: includes are resolved by the loader.
    pub fn merge(&mut self, other: Self) {
        let Self {
            install,
            http,
            net,
            build,
            env,
            registries,
            source,
            registry,
            include: _,
            credential_alias,
        } = other;
        merge_option(&mut self.install, install);
        merge_option(&mut self.http, http);
        merge_option(&mut self.net, net);
        merge_option(&mut self.build, build);
        merge_btreemap(&mut self.env, env);
        merge_btreemap_recursive(&mut self.registries, registries);
        merge_btreemap_recursive(&mut self.source, source);
        merge_option(&mut self.registry, registry);
        merge_btreemap(&mut self.credential_alias, credential_alias);
    }
}

fn join_if_relative(path: Option<&mut PathBuf>, dir: &Path) {
    match path {
        Some(path) if path.is_relative() => *path = dir.join(&*path),
        _ => (),
    }
}

fn iterate_reverse_preorder(
    fs: &dyn Fs,
    mut stack: Vec<IncludedConfig>,
    mut load_config: impl FnMut(&mut dyn io::Read, &Path) -> Result<Vec<IncludedConfig>>,
) -> Result<()> {
    // stack invariant: higher precedence config is the first out
    let mut visited_path = HashSet::new();

    while let Some(config_path) = stack.pop() {
        let Some((mut file, path)) = config_path.open(fs)? else {
            continue;
        };

        // Original path, normalized so that `parent()` of it, which relative
        // paths in the config are relative to, is not taken lexically on a
        // `..`, e.g. of `include = ["../extra.toml"]`.
        let parent = config_path.path().parent().unwrap().normalize();

        // Use the absolute, canonicalized path (expanded symlink) to track the
        // content of the config being loaded, and use the normalized parent
        // (not absolute or expanded symlink) to track the parent, as that
        // would decide all the relative path in the config.
        //
        // Even if one config file has two symlinks, the content might be different
        // if relative path is present.
        if !visited_path.insert((path.clone(), parent.clone())) {
            bail!(message!(
                "Detect deadloop in toml at `{}` with parent `{}`",
                path.display(),
                parent.display()
            ));
        }

        stack.extend(load_config(&mut file, &parent)?);
    }

    Ok(())
}

impl Config {
    fn load_from_reader_inner(reader: &mut dyn io::Read, dir: &Path) -> Result<Self> {
        let mut vec = Vec::new();
        reader.read_to_end(&mut vec)?;

        if vec.is_empty() {
            Ok(Default::default())
        } else {
            let mut config: Config = toml::from_slice(&vec)?;

            // As in Cargo, paths are relative to the parent of the dir the
            // config file is in, i.e. of `.cargo`. Only `include` is relative
            // to the dir itself. A bare `install.root` such as `tools` is still
            // cwd-relative in Cargo (deprecated), we follow its future behavior.
            let base = dir.parent().unwrap_or(dir);

            join_if_relative(
                config
                    .install
                    .as_mut()
                    .and_then(|install| install.root.as_mut()),
                base,
            );
            join_if_relative(
                config.http.as_mut().and_then(|http| http.cainfo.as_mut()),
                base,
            );
            for env in config.env.values_mut() {
                let Env::WithOptions {
                    value,
                    relative: Some(true),
                    ..
                } = env
                else {
                    continue;
                };
                let path = Path::new(&value);
                if path.is_relative() {
                    *value = base.join(path).to_string_lossy().into();
                }
            }

            for included_config in &mut config.include {
                join_if_relative(Some(included_config.path_mut()), dir);
            }

            Ok(config)
        }
    }

    /// * `dir` - path to the dir where the config.toml is located.
    ///   As in Cargo, a relative path in the config is relative to the
    ///   parent of `dir`, except for `include`, which is relative to `dir`.
    pub fn load_from_reader<R: io::Read>(fs: &dyn Fs, mut reader: R, dir: &Path) -> Result<Self> {
        fn inner(fs: &dyn Fs, reader: &mut dyn io::Read, dir: &Path) -> Result<Config> {
            let mut root_config = Config::load_from_reader_inner(reader, dir)?;

            iterate_reverse_preorder(fs, mem::take(&mut root_config.include), |file, parent| {
                let mut config = Config::load_from_reader_inner(file, parent)?;
                let includes = mem::take(&mut config.include);
                root_config.merge(config);
                Ok(includes)
            })?;

            Ok(root_config)
        }

        inner(fs, &mut reader, dir)
    }

    pub fn load_from_path(fs: &dyn Fs, path: impl AsRef<Path>) -> Result<Self> {
        fn inner(fs: &dyn Fs, path: &Path) -> Result<Config> {
            match fs.open_if_exists(path)? {
                // Any regular file must have a parent dir
                Some(file) => Config::load_from_reader(fs, file, path.parent().unwrap()),
                None => Ok(Default::default()),
            }
        }

        inner(fs, path.as_ref())
    }

    pub fn get_registry_index(&self, name: &str) -> Option<&str> {
        let registry = self.registries.get(name)?;

        if let Some(name) = registry.replace_with.as_deref() {
            self.get_registry_index(name)
        } else {
            registry.index.as_deref()
        }
    }

    pub fn get_registry(&self, name: &str) -> Option<&Registry> {
        let registry = self.registries.get(name)?;

        if let Some(name) = registry.replace_with.as_deref() {
            self.get_registry(name)
        } else {
            Some(registry)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use binstalk::fs::NativeFs;
    use binstalk_types::errors::FrameExt;

    use std::{io::Cursor, path::MAIN_SEPARATOR};

    use compact_str::{ToCompactString, format_compact};

    const CONFIG: &str = r#"
[env]
# Set ENV_VAR_NAME=value for any process run by Cargo
ENV_VAR_NAME = "value"
# Set even if already present in environment
ENV_VAR_NAME_2 = { value = "value", force = true }
# Value is relative to the parent of the .cargo directory containing `config.toml`, make absolute
ENV_VAR_NAME_3 = { value = "relative-path", relative = true }

[http]
debug = false               # HTTP debugging
proxy = "host:port"         # HTTP proxy in libcurl format
timeout = 30                # timeout for each HTTP request, in seconds
cainfo = "cert.pem"         # path to Certificate Authority (CA) bundle
ssl-version.min = "tlsv1.3" # minimum TLS version

[net]
retry = 5                   # network retries

[build]
jobs = -1                   # number of parallel jobs, defaults to # of CPUs

[install]
root = "/some/path"         # `cargo install` destination directory

[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token"

[registry]
default = "private-registry"
credential-provider = "cargo:token"
global-credential-providers = ["cargo:token", "cargo:libsecret"]

[credential-alias]
custom = ["cargo-credential-example", "--account", "test"]
    "#;

    #[test]
    fn test_relative_install_root_and_include() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let cargo_home = home.join(".cargo");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(
            cargo_home.join("config.toml"),
            "include = ['extra.toml', '../outside.toml']\n[install]\nroot = 'tools'\n",
        )
        .unwrap();
        // `include` is relative to the dir of the config file itself.
        std::fs::write(
            cargo_home.join("extra.toml"),
            "[http]\ncainfo = 'cert.pem'\n",
        )
        .unwrap();
        // Paths in a file included from another dir are relative to the
        // parent of that dir.
        std::fs::write(
            home.join("outside.toml"),
            "[env]\nX = { value = 'x', relative = true }\n",
        )
        .unwrap();

        let config =
            Config::load_from_path(&NativeFs::default(), cargo_home.join("config.toml")).unwrap();

        assert_eq!(config.install.unwrap().root.unwrap(), home.join("tools"));
        assert_eq!(config.http.unwrap().cainfo.unwrap(), home.join("cert.pem"));
        assert_eq!(
            config.env.get("X").unwrap(),
            &Env::WithOptions {
                value: dir.path().join("x").to_string_lossy().into(),
                force: None,
                relative: Some(true),
            }
        );
    }

    #[test]
    fn test_missing_include() {
        let dir = tempfile::TempDir::new().unwrap();
        let load = |include| {
            Config::load_from_reader(
                &NativeFs::default(),
                Cursor::new(format!("include = [{include}]\n[net]\nretry = 5\n")),
                dir.path(),
            )
        };

        let config = load("{ path = 'missing.toml', optional = true }").unwrap();
        assert_eq!(config.net.unwrap().retry, Some(5));

        let err = load("'missing.toml'").unwrap_err();
        assert!(err.display_chain().to_string().contains("missing.toml"));
    }

    #[test]
    fn test_loading() {
        // Relative paths are relative to the parent of the `.cargo` dir.
        let config = Config::load_from_reader(
            &NativeFs::default(),
            Cursor::new(&CONFIG),
            &Path::new("root").join(".cargo"),
        )
        .unwrap();

        assert_eq!(
            config.install.unwrap().root.as_deref().unwrap(),
            Path::new("/some/path")
        );

        let http = config.http.unwrap();
        assert_eq!(http.proxy.unwrap(), CompactString::const_new("host:port"));
        assert_eq!(http.timeout.unwrap(), 30);
        assert_eq!(http.cainfo.unwrap(), Path::new("root").join("cert.pem"));
        assert_eq!(http.min_ssl_version.as_deref(), Some("tlsv1.3"));
        assert_eq!(config.net.unwrap().retry, Some(5));
        assert_eq!(config.build.unwrap().jobs, Some(Jobs::Number(-1)));

        let env = config.env;
        assert_eq!(env.len(), 3);
        assert_eq!(
            env.get("ENV_VAR_NAME").unwrap(),
            &Env::Value(CompactString::const_new("value"))
        );
        assert_eq!(
            env.get("ENV_VAR_NAME_2").unwrap(),
            &Env::WithOptions {
                value: CompactString::new("value"),
                force: Some(true),
                relative: None,
            }
        );
        assert_eq!(
            env.get("ENV_VAR_NAME_3").unwrap(),
            &Env::WithOptions {
                value: format_compact!("root{MAIN_SEPARATOR}relative-path"),
                force: None,
                relative: Some(true),
            }
        );

        let registries = config.registries;
        let private_registry = registries.get("private-registry").unwrap();
        assert_eq!(
            private_registry.index.as_deref(),
            Some("sparse+https://registry.example.com/index/")
        );
        assert!(matches!(
            private_registry.credential_provider.as_ref(),
            Some(CredentialProvider::String(provider)) if provider == "cargo:token"
        ));

        let mut registry = config.registry.unwrap();
        assert_eq!(registry.default.as_deref(), Some("private-registry"));
        assert!(matches!(
            registry.credential_provider.as_ref(),
            Some(CredentialProvider::String(provider)) if provider == "cargo:token"
        ));
        assert_eq!(
            registry
                .global_credential_providers
                .as_mut()
                .map(VecDeque::make_contiguous)
                .as_deref(),
            Some(
                &[
                    CompactString::const_new("cargo:token"),
                    CompactString::const_new("cargo:libsecret"),
                ][..]
            )
        );

        let aliases = config.credential_alias;
        assert!(matches!(
            aliases.get("custom"),
            Some(CredentialProvider::Array(provider))
                if provider
                    == &[
                        CompactString::const_new("cargo-credential-example"),
                        CompactString::const_new("--account"),
                        CompactString::const_new("test"),
                    ]
        ));
    }

    #[test]
    fn test_merge_config() {
        let mut config = Config {
            // Covered by test_merge_install_http_include
            install: None,
            http: None,
            net: None,
            build: None,
            include: Vec::new(),
            // Same strategy as env
            credential_alias: BTreeMap::new(),

            env: BTreeMap::from([
                (CompactString::new("1"), Env::Value(CompactString::new("1"))),
                (CompactString::new("2"), Env::Value(CompactString::new("2"))),
            ]),
            registries: BTreeMap::from([
                (
                    CompactString::new("1"),
                    Registry {
                        index: None,
                        replace_with: None,
                        credential_provider: None,
                    },
                ),
                (
                    CompactString::new("2"),
                    Registry {
                        index: Some(CompactString::new("!")),
                        replace_with: None,
                        credential_provider: None,
                    },
                ),
            ]),
            source: BTreeMap::new(),
            registry: Some(DefaultRegistry {
                default: Some(CompactString::new("1")),
                credential_provider: None,
                global_credential_providers: Some(VecDeque::from([CompactString::new("left")])),
            }),
        };
        config.merge(Config {
            install: None,
            http: None,
            net: None,
            build: None,
            include: Vec::new(),
            credential_alias: BTreeMap::new(),

            env: BTreeMap::from([
                (
                    CompactString::new("2"),
                    Env::Value(CompactString::new("qwewrd")),
                ),
                (CompactString::new("3"), Env::Value(CompactString::new("3"))),
            ]),
            registries: BTreeMap::from([
                (
                    CompactString::new("2"),
                    Registry {
                        index: Some(CompactString::new("indexex")),
                        replace_with: Some(CompactString::new("ere")),
                        credential_provider: None,
                    },
                ),
                (
                    CompactString::new("3"),
                    Registry {
                        index: None,
                        replace_with: Some(CompactString::new("re")),
                        credential_provider: Some(CredentialProvider::String(CompactString::new(
                            "213",
                        ))),
                    },
                ),
            ]),
            source: BTreeMap::new(),
            registry: Some(DefaultRegistry {
                default: Some(CompactString::new("www1")),
                credential_provider: Some(CredentialProvider::String(CompactString::new("ww213"))),
                global_credential_providers: Some(
                    ["right", "2"].into_iter().map(Into::into).collect(),
                ),
            }),
        });

        assert_eq!(
            config.env,
            [1, 2, 3]
                .iter()
                .map(ToCompactString::to_compact_string)
                .map(|s| (s.clone(), Env::Value(s)))
                .collect::<BTreeMap<_, _>>(),
        );

        assert_eq!(
            config.registries.keys().collect::<Vec<_>>(),
            ["1", "2", "3"]
        );

        let registry_1 = config.registries.remove("1").unwrap();
        assert_eq!(registry_1.index, None);
        assert_eq!(registry_1.replace_with, None);
        assert!(registry_1.credential_provider.is_none());

        let registry_2 = config.registries.remove("2").unwrap();
        assert_eq!(registry_2.index, Some(CompactString::new("!")));
        assert_eq!(registry_2.replace_with, Some(CompactString::new("ere")));
        assert!(registry_2.credential_provider.is_none());

        let registry_3 = config.registries.remove("3").unwrap();
        assert_eq!(registry_3.index, None);
        assert_eq!(registry_3.replace_with, Some(CompactString::new("re")));
        assert!(
            matches!(registry_3.credential_provider.unwrap(), CredentialProvider::String(v) if v == "213")
        );

        let default_registry = config.registry.unwrap();
        assert_eq!(default_registry.default, Some(CompactString::new("1")));
        assert!(
            matches!(default_registry.credential_provider.unwrap(), CredentialProvider::String(v) if v == "ww213")
        );
        assert_eq!(
            default_registry.global_credential_providers.unwrap(),
            ["right", "2", "left"]
                .into_iter()
                .map(CompactString::new)
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn test_source_deserialization() {
        let config = Config::load_from_reader(
            &NativeFs::default(),
            r#"
[source.crates-io]
replace-with = "mirror"
directory = "ignored"

[source.mirror]
registry = "sparse+https://mirror.example.com/index/"
local-registry = "ignored"
"#
            .as_bytes(),
            Path::new(""),
        )
        .unwrap();

        let crates_io = config.source.get("crates-io").unwrap();
        assert_eq!(crates_io.replace_with.as_deref(), Some("mirror"));
        assert_eq!(crates_io.registry, None);

        let mirror = config.source.get("mirror").unwrap();
        assert_eq!(mirror.replace_with, None);
        assert_eq!(
            mirror.registry.as_deref(),
            Some("sparse+https://mirror.example.com/index/")
        );
    }

    #[test]
    fn test_merge_source() {
        let mut config = Config {
            source: BTreeMap::from([(
                CompactString::new("mirror"),
                Source {
                    replace_with: Some(CompactString::new("private")),
                    registry: None,
                },
            )]),
            ..Default::default()
        };
        config.merge(Config {
            source: BTreeMap::from([
                (
                    CompactString::new("mirror"),
                    Source {
                        replace_with: Some(CompactString::new("ignored")),
                        registry: Some(CompactString::new(
                            "sparse+https://mirror.example.com/index/",
                        )),
                    },
                ),
                (
                    CompactString::new("other"),
                    Source {
                        replace_with: None,
                        registry: Some(CompactString::new(
                            "sparse+https://other.example.com/index/",
                        )),
                    },
                ),
            ]),
            ..Default::default()
        });

        let mirror = config.source.get("mirror").unwrap();
        assert_eq!(mirror.replace_with.as_deref(), Some("private"));
        assert_eq!(
            mirror.registry.as_deref(),
            Some("sparse+https://mirror.example.com/index/")
        );
        assert!(config.source.contains_key("other"));
    }

    #[test]
    fn test_merge_install_http_include() {
        let mut config = Config {
            install: None,
            http: Some(Http {
                proxy: Some(CompactString::new("left:1")),
                timeout: None,
                cainfo: None,
                min_ssl_version: None,
            }),
            include: vec![IncludedConfig::Path(PathBuf::from("left.toml"))],
            ..Default::default()
        };
        config.merge(Config {
            install: Some(Install {
                root: Some(PathBuf::from("/right")),
            }),
            http: Some(Http {
                proxy: Some(CompactString::new("right:2")),
                timeout: Some(7),
                cainfo: Some(PathBuf::from("right.pem")),
                min_ssl_version: Some(CompactString::new("tlsv1.3")),
            }),
            net: Some(Net { retry: Some(3) }),
            build: Some(Build {
                jobs: Some(Jobs::Number(2)),
            }),
            include: vec![IncludedConfig::Path(PathBuf::from("right.toml"))],
            ..Default::default()
        });

        // `None` on the left is filled in wholesale.
        assert_eq!(
            config.install.unwrap().root.as_deref(),
            Some(Path::new("/right"))
        );
        assert_eq!(config.net.unwrap().retry, Some(3));
        assert_eq!(config.build.unwrap().jobs, Some(Jobs::Number(2)));

        // `Some` on both sides merges field by field, left winning.
        let http = config.http.unwrap();
        assert_eq!(http.proxy.as_deref(), Some("left:1"));
        assert_eq!(http.timeout, Some(7));
        assert_eq!(http.cainfo.as_deref(), Some(Path::new("right.pem")));
        assert_eq!(http.min_ssl_version.as_deref(), Some("tlsv1.3"));

        // `include` is never merged.
        assert_eq!(
            config
                .include
                .iter()
                .map(IncludedConfig::path)
                .collect::<Vec<_>>(),
            [Path::new("left.toml")]
        );
    }

    #[test]
    fn test_default_jobs() {
        let config = Config::load_from_reader(
            &NativeFs::default(),
            &b"build.jobs = 'default'"[..],
            Path::new(""),
        );
        assert_eq!(
            config.unwrap().build.unwrap().jobs,
            Some(Jobs::String(CompactString::const_new("default")))
        );
    }

    /// As in Cargo, `ssl-version` tables are merged: one with only a `max`
    /// doesn't hide the `min` of a lower-precedence config.
    #[test]
    fn test_merge_ssl_version_tables() {
        let load = |config: &str| {
            Config::load_from_reader(&NativeFs::default(), config.as_bytes(), Path::new(""))
                .unwrap()
        };

        let mut config = load("[http]\nssl-version.max = 'tlsv1.3'");
        config.merge(load("[http]\nssl-version.min = 'tlsv1.3'"));

        assert_eq!(
            config.http.unwrap().min_ssl_version.as_deref(),
            Some("tlsv1.3")
        );
    }
}
