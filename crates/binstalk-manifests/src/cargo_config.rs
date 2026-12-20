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
    errors::{Result, bail},
    message,
};
use compact_str::CompactString;
use fs_lock::FileLock;
use home::cargo_home;
use normalize_path::NormalizePath;
use serde::Deserialize;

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
    pub cainfo: Option<PathBuf>,
}

impl Merge for Http {
    fn merge(&mut self, other: Self) {
        let Self {
            proxy,
            timeout,
            cainfo,
        } = other;
        overwrite_none(&mut self.proxy, proxy);
        overwrite_none(&mut self.timeout, timeout);
        overwrite_none(&mut self.cainfo, cainfo);
    }
}

/// A Cargo source definition used to locate or replace dependency sources.
///
/// Source definitions can redirect a registry to another source and describe
/// the location of registry, directory, or Git-backed dependencies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Source {
    /// Name of the source that replaces this source.
    #[serde(rename = "replace-with")]
    pub replace_with: Option<CompactString>,
    /// Registry URL that provides this source.
    pub registry: Option<CompactString>,
    /// Filesystem path to a local registry checkout.
    #[serde(rename = "local-registry")]
    pub local_registry: Option<PathBuf>,
    /// Filesystem path to a directory source.
    pub directory: Option<PathBuf>,
    /// Git URL that provides this source.
    pub git: Option<CompactString>,
    /// Git branch selected from the source repository.
    pub branch: Option<CompactString>,
    /// Git tag selected from the source repository.
    pub tag: Option<CompactString>,
    /// Git revision selected from the source repository.
    pub rev: Option<CompactString>,
}

impl Merge for Source {
    fn merge(&mut self, other: Self) {
        let Self {
            replace_with,
            registry,
            local_registry,
            directory,
            git,
            branch,
            tag,
            rev,
        } = other;
        overwrite_none(&mut self.replace_with, replace_with);
        overwrite_none(&mut self.registry, registry);
        overwrite_none(&mut self.local_registry, local_registry);
        overwrite_none(&mut self.directory, directory);
        overwrite_none(&mut self.git, git);
        overwrite_none(&mut self.branch, branch);
        overwrite_none(&mut self.tag, tag);
        overwrite_none(&mut self.rev, rev);
    }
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

    pub fn path_mut(&mut self) -> &mut PathBuf {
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

    fn open(&self) -> io::Result<Option<FileLock>> {
        let path = self.path().canonicalize()?;

        match File::open(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound && self.optional() => Ok(None),
            res => Ok(Some(FileLock::new_shared(res?)?.set_file_path(path))),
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
    #[serde(default)]
    pub env: BTreeMap<CompactString, Env>,
    #[serde(default)]
    pub registries: BTreeMap<CompactString, Registry>,
    pub registry: Option<DefaultRegistry>,
    #[serde(default)]
    pub source: BTreeMap<CompactString, Source>,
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
            env,
            registries,
            registry,
            source,
            include: _,
            credential_alias,
        } = other;
        merge_option(&mut self.install, install);
        merge_option(&mut self.http, http);
        merge_btreemap(&mut self.env, env);
        merge_btreemap_recursive(&mut self.registries, registries);
        merge_option(&mut self.registry, registry);
        merge_btreemap_recursive(&mut self.source, source);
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
    mut stack: Vec<IncludedConfig>,
    mut load_config: impl FnMut(&mut dyn io::Read, &Path) -> Result<Vec<IncludedConfig>>,
) -> Result<()> {
    // stack invariant: higher precedence config is the first out
    let mut visited_path = HashSet::new();

    while let Some(config_path) = stack.pop() {
        let Some(file) = config_path.open()? else {
            continue;
        };

        let path = file.get_file_path().unwrap(); // canonicalized path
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
        if !visited_path.insert((path.to_owned(), parent.clone())) {
            bail!(message!(
                "Detect deadloop in toml at `{}` with parent `{}`",
                path.display(),
                parent.display()
            ));
        }

        stack.extend(load_config(&mut (&file), &parent)?);
    }

    Ok(())
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        Ok(cargo_home()?.join("config.toml"))
    }

    pub fn load() -> Result<Self> {
        Self::load_from_path(Self::default_path()?)
    }

    /// Load Cargo's configuration from the specified Cargo home directory.
    ///
    /// Cargo prefers the extensionless `config` file when both supported
    /// filenames exist. If neither exists, this returns an empty config.
    pub fn load_from_home(cargo_home: impl AsRef<Path>) -> Result<Self> {
        fn inner(cargo_home: &Path) -> Result<Config> {
            let legacy_path = cargo_home.join("config");
            let path = if legacy_path.try_exists()? {
                legacy_path
            } else {
                cargo_home.join("config.toml")
            };

            Config::load_from_path(path)
        }

        inner(cargo_home.as_ref())
    }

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
            for source in config.source.values_mut() {
                join_if_relative(source.local_registry.as_mut(), base);
                join_if_relative(source.directory.as_mut(), base);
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
    pub fn load_from_reader<R: io::Read>(mut reader: R, dir: &Path) -> Result<Self> {
        fn inner(reader: &mut dyn io::Read, dir: &Path) -> Result<Config> {
            let mut root_config = Config::load_from_reader_inner(reader, dir)?;

            iterate_reverse_preorder(mem::take(&mut root_config.include), |file, parent| {
                let mut config = Config::load_from_reader_inner(file, parent)?;
                let includes = mem::take(&mut config.include);
                root_config.merge(config);
                Ok(includes)
            })?;

            Ok(root_config)
        }

        inner(&mut reader, dir)
    }

    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        fn inner(path: &Path) -> Result<Config> {
            match File::open(path) {
                Ok(file) => {
                    let file = FileLock::new_shared(file)?.set_file_path(path);
                    // Any regular file must have a parent dir
                    Config::load_from_reader(file, path.parent().unwrap())
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
                Err(err) => Err(err.into()),
            }
        }

        inner(path.as_ref())
    }

    pub fn get_registry_index(&self, name: &str) -> Option<&str> {
        self.get_registry(name)?.index.as_deref()
    }

    pub fn get_registry(&self, name: &str) -> Option<&Registry> {
        fn inner<'config>(
            config: &'config Config,
            name: &str,
            visited: &mut HashSet<&'config str>,
        ) -> Option<&'config Registry> {
            let (name, registry) = config.registries.get_key_value(name)?;

            // Registry replacement names form a graph. Returning no registry
            // on a repeated name keeps malformed cyclic configuration from
            // recursing indefinitely.
            if !visited.insert(name.as_str()) {
                return None;
            }

            if let Some(name) = registry.replace_with.as_deref() {
                inner(config, name, visited)
            } else {
                Some(registry)
            }
        }

        inner(self, name, &mut HashSet::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let dir = binstalk_types::TempDir::new().unwrap();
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

        let config = Config::load_from_path(cargo_home.join("config.toml")).unwrap();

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
    fn test_source_deserialization() {
        let config = Config::load_from_reader(
            Cursor::new(
                r#"
[source.mirror]
replace-with = "replacement"
registry = "sparse+https://registry.example.com/index/"
local-registry = "local-registry"
directory = "vendor"
git = "https://example.com/repository.git"
branch = "main"
tag = "v1.0.0"
rev = "deadbeef"
"#,
            ),
            &Path::new("project").join(".cargo"),
        )
        .unwrap();

        assert_eq!(
            config.source.get("mirror"),
            Some(&Source {
                replace_with: Some(CompactString::new("replacement")),
                registry: Some(CompactString::new(
                    "sparse+https://registry.example.com/index/",
                )),
                local_registry: Some(PathBuf::from("project").join("local-registry")),
                directory: Some(PathBuf::from("project").join("vendor")),
                git: Some(CompactString::new("https://example.com/repository.git")),
                branch: Some(CompactString::new("main")),
                tag: Some(CompactString::new("v1.0.0")),
                rev: Some(CompactString::new("deadbeef")),
            })
        );
    }

    #[test]
    fn test_relative_source_paths_and_include() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let cargo_home = home.join(".cargo");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(
            cargo_home.join("config.toml"),
            r#"
include = ["extra.toml", "../outside.toml"]

[source.root]
directory = "root-directory"
local-registry = "root-registry"
"#,
        )
        .unwrap();
        std::fs::write(
            cargo_home.join("extra.toml"),
            r#"
[source.included]
directory = "included-directory"
local-registry = "included-registry"
"#,
        )
        .unwrap();
        std::fs::write(
            home.join("outside.toml"),
            r#"
[source.outside]
directory = "outside-directory"
local-registry = "outside-registry"
"#,
        )
        .unwrap();

        let config = Config::load_from_path(cargo_home.join("config.toml")).unwrap();

        let root = config.source.get("root").unwrap();
        assert_eq!(
            root.directory.as_deref(),
            Some(home.join("root-directory").as_path())
        );
        assert_eq!(
            root.local_registry.as_deref(),
            Some(home.join("root-registry").as_path())
        );

        let included = config.source.get("included").unwrap();
        assert_eq!(
            included.directory.as_deref(),
            Some(home.join("included-directory").as_path())
        );
        assert_eq!(
            included.local_registry.as_deref(),
            Some(home.join("included-registry").as_path())
        );

        let outside = config.source.get("outside").unwrap();
        assert_eq!(
            outside.directory.as_deref(),
            Some(dir.path().join("outside-directory").as_path())
        );
        assert_eq!(
            outside.local_registry.as_deref(),
            Some(dir.path().join("outside-registry").as_path())
        );
    }

    #[test]
    fn test_loading() {
        // Relative paths are relative to the parent of the `.cargo` dir.
        let config =
            Config::load_from_reader(Cursor::new(&CONFIG), &Path::new("root").join(".cargo"))
                .unwrap();

        assert_eq!(
            config.install.unwrap().root.as_deref().unwrap(),
            Path::new("/some/path")
        );

        let http = config.http.unwrap();
        assert_eq!(http.proxy.unwrap(), CompactString::const_new("host:port"));
        assert_eq!(http.timeout.unwrap(), 30);
        assert_eq!(http.cainfo.unwrap(), Path::new("root").join("cert.pem"));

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
            registry: Some(DefaultRegistry {
                default: Some(CompactString::new("1")),
                credential_provider: None,
                global_credential_providers: Some(VecDeque::from([CompactString::new("left")])),
            }),
            source: BTreeMap::new(),
        };
        config.merge(Config {
            install: None,
            http: None,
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
            registry: Some(DefaultRegistry {
                default: Some(CompactString::new("www1")),
                credential_provider: Some(CredentialProvider::String(CompactString::new("ww213"))),
                global_credential_providers: Some(
                    ["right", "2"].into_iter().map(Into::into).collect(),
                ),
            }),
            source: BTreeMap::new(),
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
    fn test_merge_source_config() {
        let mut config = Config {
            source: BTreeMap::from([(
                CompactString::new("shared"),
                Source {
                    replace_with: None,
                    registry: Some(CompactString::new("left-registry")),
                    directory: Some(PathBuf::from("left-directory")),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        config.merge(Config {
            source: BTreeMap::from([
                (
                    CompactString::new("shared"),
                    Source {
                        replace_with: Some(CompactString::new("replacement")),
                        registry: Some(CompactString::new("right-registry")),
                        directory: Some(PathBuf::from("right-directory")),
                        branch: Some(CompactString::new("right-branch")),
                        ..Default::default()
                    },
                ),
                (
                    CompactString::new("new"),
                    Source {
                        git: Some(CompactString::new("https://example.com/repository.git")),
                        tag: Some(CompactString::new("v1")),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        });

        assert_eq!(
            config.source.get("shared"),
            Some(&Source {
                replace_with: Some(CompactString::new("replacement")),
                registry: Some(CompactString::new("left-registry")),
                directory: Some(PathBuf::from("left-directory")),
                branch: Some(CompactString::new("right-branch")),
                ..Default::default()
            })
        );
        assert_eq!(
            config.source.get("new"),
            Some(&Source {
                git: Some(CompactString::new("https://example.com/repository.git")),
                tag: Some(CompactString::new("v1")),
                ..Default::default()
            })
        );
    }

    #[test]
    fn test_load_from_home_prefers_config() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let cargo_home = dir.path().join("cargo-home");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(
            cargo_home.join("config"),
            "[http]\nproxy = 'extensionless'\n",
        )
        .unwrap();
        std::fs::write(cargo_home.join("config.toml"), "[http]\nproxy = 'toml'\n").unwrap();

        let config = Config::load_from_home(&cargo_home).unwrap();

        assert_eq!(config.http.unwrap().proxy.as_deref(), Some("extensionless"));
    }

    #[test]
    fn test_load_from_home_uses_config_toml_fallback() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let cargo_home = dir.path().join("cargo-home");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(cargo_home.join("config.toml"), "[http]\nproxy = 'toml'\n").unwrap();

        let config = Config::load_from_home(&cargo_home).unwrap();

        assert_eq!(config.http.unwrap().proxy.as_deref(), Some("toml"));
    }

    #[test]
    fn test_load_from_home_defaults_when_config_is_missing() {
        let dir = binstalk_types::TempDir::new().unwrap();

        let config = Config::load_from_home(dir.path()).unwrap();

        assert!(config.install.is_none());
        assert!(config.http.is_none());
        assert!(config.env.is_empty());
        assert!(config.registries.is_empty());
        assert!(config.registry.is_none());
        assert!(config.source.is_empty());
        assert!(config.include.is_empty());
        assert!(config.credential_alias.is_empty());
    }

    #[test]
    fn test_registry_replacement_cycle_returns_none() {
        let config: Config = toml::from_str(
            r#"
[registries.a]
replace-with = "b"

[registries.b]
replace-with = "a"
"#,
        )
        .unwrap();

        assert_eq!(config.get_registry_index("a"), None);
        assert!(config.get_registry("a").is_none());
    }

    #[test]
    fn test_merge_install_http_include() {
        let mut config = Config {
            install: None,
            http: Some(Http {
                proxy: Some(CompactString::new("left:1")),
                timeout: None,
                cainfo: None,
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
            }),
            include: vec![IncludedConfig::Path(PathBuf::from("right.toml"))],
            ..Default::default()
        });

        // `None` on the left is filled in wholesale.
        assert_eq!(
            config.install.unwrap().root.as_deref(),
            Some(Path::new("/right"))
        );

        // `Some` on both sides merges field by field, left winning.
        let http = config.http.unwrap();
        assert_eq!(http.proxy.as_deref(), Some("left:1"));
        assert_eq!(http.timeout, Some(7));
        assert_eq!(http.cainfo.as_deref(), Some(Path::new("right.pem")));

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
}
