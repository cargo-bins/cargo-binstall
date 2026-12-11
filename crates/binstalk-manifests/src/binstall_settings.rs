//! binstall's settings, `binstall.toml` in the cargo home by default.

use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

use binstalk_types::{SecretString, cargo_toml_binstall::Strategy};
use compact_str::CompactString;
use fs_lock::FileLock;
use miette::Diagnostic;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing::debug;
use zeroize::Zeroizing;

/// The settings, with the mirrors of `[mirrors]` as `M`.
///
/// `M` is made from a `FROM = TO` entry with `TryFrom`, whose error must not
/// hold `TO`, which may have credentials, and turned back into one with
/// `From<&M>`, `TO` with its credentials. Its `Debug` must not show them: the
/// settings are logged.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    default,
    bound(
        serialize = "for<'a> &'a M: Into<(&'a str, &'a str)>",
        deserialize = "M: TryFrom<(String, SecretString), Error: fmt::Display>"
    )
)]
pub struct Settings<M = RawMirror> {
    pub confirm: bool,
    pub install_path: Option<PathBuf>,
    pub track_installs: bool,
    pub continue_on_failure: bool,
    pub targets: Option<Vec<String>>,
    pub strategies: Vec<Strategy>,
    pub telemetry: Telemetry,
    /// A `[mirrors]` table of `FROM = TO`, see `--mirror`, in the order
    /// written.
    #[serde(with = "mirrors_table", skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<M>,
}

impl<M> Default for Settings<M> {
    fn default() -> Self {
        Self {
            confirm: true,
            install_path: None,
            track_installs: true,
            continue_on_failure: false,
            targets: None,
            strategies: vec![],
            telemetry: Telemetry::default(),
            mirrors: vec![],
        }
    }
}

/// A mirror as written.
#[derive(Clone, Debug)]
pub struct RawMirror {
    pub from: CompactString,
    /// It may hold credentials.
    pub to: SecretString,
}

impl From<(String, SecretString)> for RawMirror {
    fn from((from, to): (String, SecretString)) -> Self {
        Self {
            from: from.into(),
            to,
        }
    }
}

impl<'a> From<&'a RawMirror> for (&'a str, &'a str) {
    fn from(mirror: &'a RawMirror) -> Self {
        (&mirror.from, &mirror.to)
    }
}

mod mirrors_table {
    use std::{fmt, marker::PhantomData};

    use binstalk_types::SecretString;
    use serde::{
        Deserialize, Deserializer, Serializer,
        de::{self, DeserializeSeed, MapAccess, Unexpected, Visitor},
    };

    pub(super) fn serialize<M, S: Serializer>(
        mirrors: &[M],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        for<'a> &'a M: Into<(&'a str, &'a str)>,
    {
        serializer.collect_map(mirrors.iter().map(Into::into))
    }

    pub(super) fn deserialize<'de, M, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<M>, D::Error>
    where
        M: TryFrom<(String, SecretString), Error: fmt::Display>,
    {
        deserializer.deserialize_map(Table(PhantomData))
    }

    struct Table<M>(PhantomData<M>);

    impl<'de, M> Visitor<'de> for Table<M>
    where
        M: TryFrom<(String, SecretString), Error: fmt::Display>,
    {
        type Value = Vec<M>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a table of `FROM = TO`")
        }

        /// Not [`Unexpected::Str`], which puts the string, maybe a `TO`
        /// with credentials, in the error.
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Err(E::invalid_type(Unexpected::Other("string"), &self))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut mirrors = Vec::with_capacity(map.size_hint().unwrap_or_default());
            while let Some(from) = map.next_key::<String>()? {
                mirrors.push(map.next_value_seed(Entry(from, PhantomData))?);
            }
            Ok(mirrors)
        }
    }

    /// `TO`, parsed with its `FROM` while the value is deserialized, so that
    /// an error has the entry's line, not the table's.
    struct Entry<M>(String, PhantomData<M>);

    impl<'de, M> DeserializeSeed<'de> for Entry<M>
    where
        M: TryFrom<(String, SecretString), Error: fmt::Display>,
    {
        type Value = M;

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<M, D::Error> {
            let to = String::deserialize(deserializer)?;
            M::try_from((self.0, SecretString::from_string(to))).map_err(de::Error::custom)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Telemetry {
    pub enabled: bool,
    pub consent_asked: bool,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            enabled: true,
            consent_asked: false,
        }
    }
}

/// Why the settings file could not be loaded or saved.
#[derive(Debug, Diagnostic, Error)]
#[non_exhaustive]
pub enum SettingsError {
    #[error("settings file {} has no parent directory", path.display())]
    NoParent { path: PathBuf },

    #[error("I/O error on settings file {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// Only the line, not the text there: it may hold a mirror's
    /// credentials.
    #[error("invalid settings file {} on line {line}: {message}", path.display())]
    Invalid {
        path: PathBuf,
        line: usize,
        message: Box<str>,
    },

    #[error("failed to write settings: {0}")]
    Serialize(#[from] toml_edit::ser::Error),
}

impl SettingsError {
    fn io(path: &Path) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl<M> Settings<M>
where
    M: TryFrom<(String, SecretString), Error: fmt::Display> + fmt::Debug,
    for<'a> &'a M: Into<(&'a str, &'a str)>,
{
    pub fn telemetry_consent(&mut self, enable: bool) {
        self.telemetry.consent_asked = true;
        self.telemetry.enabled = enable;
    }

    /// Loads the settings at `path`, creating the file with the default
    /// settings if there is none.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, SettingsError> {
        Self::load(path.as_ref())
    }

    /// Saves the telemetry settings to the file at `path`, keeping the rest
    /// of the file's settings as they are.
    pub fn save_to_path(&self, path: impl AsRef<Path>) -> Result<(), SettingsError> {
        self.save(path.as_ref())
    }

    fn load(path: &Path) -> Result<Self, SettingsError> {
        let parent = path
            .parent()
            .ok_or_else(|| SettingsError::NoParent { path: path.into() })?;
        fs::create_dir_all(parent).map_err(SettingsError::io(path))?;

        debug!(?path, "checking if settings file exists");
        if !path.exists() {
            debug!(?path, "trying to create new settings file");

            let mut tempfile = NamedTempFile::new_in(parent).map_err(SettingsError::io(path))?;
            let settings = Self::default();
            settings.write(tempfile.as_file_mut(), path)?;

            if tempfile.persist_noclobber(path).is_ok() {
                return Ok(settings);
            }
        }

        debug!(?path, "loading binstall settings");
        let mut file = File::open(path)
            .and_then(FileLock::new_shared)
            .map_err(SettingsError::io(path))?;
        let settings = Self::read_from_file(&mut file, path)?;

        debug!(?settings, "loaded binstall settings");
        Ok(settings)
    }

    fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .append(false)
            .open(path)
            .and_then(FileLock::new_exclusive)
            .map_err(SettingsError::io(path))?;
        let mut settings = Self::read_from_file(&mut file, path)?;
        settings.telemetry = self.telemetry.clone();
        file.rewind().map_err(SettingsError::io(path))?;
        settings.write(&mut file, path)
    }

    fn write(&self, file: &mut File, path: &Path) -> Result<(), SettingsError> {
        // It may hold a mirror's credentials. Best effort: toml_edit's own
        // copies while serializing aren't zeroed.
        let settings = Zeroizing::new(toml_edit::ser::to_string_pretty(self)?);
        file.write_all(settings.as_bytes())
            .and_then(|()| file.set_len(settings.len().try_into().unwrap()))
            .map_err(SettingsError::io(path))
    }

    fn read_from_file(file: &mut File, path: &Path) -> Result<Self, SettingsError> {
        // It may hold a mirror's credentials, so it's zeroed. Sized for the
        // file so that it doesn't grow, which would leave copies behind. Best
        // effort: toml_edit's parsed values, and the whole file in its errors,
        // aren't zeroed.
        let len = file.metadata().map_err(SettingsError::io(path))?.len();
        let mut settings =
            Zeroizing::new(String::with_capacity(len.try_into().unwrap_or_default()));
        file.read_to_string(&mut settings)
            .map_err(SettingsError::io(path))?;

        toml_edit::de::from_str(&settings).map_err(|err| SettingsError::Invalid {
            path: path.into(),
            line: err
                .span()
                .map_or(1, |span| settings[..span.start].matches('\n').count() + 1),
            message: err.message().into(),
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn mirrors_round_trip() {
        let toml = r#"
[mirrors]
"https://github.com/" = "https://user:p%40ss@artifactory.example.com/github/"
"#;
        let settings: Settings = toml_edit::de::from_str(toml).unwrap();
        assert_eq!(settings.mirrors.len(), 1);
        // Logged without the password.
        assert!(!format!("{settings:?}").contains("p%40ss"));
        // `Settings::save` writes it back as it was.
        assert!(toml_edit::ser::to_string(&settings).unwrap().contains(
            r#""https://github.com/" = "https://user:p%40ss@artifactory.example.com/github/""#
        ));

        // Not written when there are none.
        let settings: Settings = toml_edit::de::from_str("").unwrap();
        assert!(
            !toml_edit::ser::to_string(&settings)
                .unwrap()
                .contains("mirrors")
        );
    }

    #[test]
    fn load_and_save() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join("binstall.toml");

        // Created with the defaults.
        let mut settings = Settings::<RawMirror>::load_from_path(&path).unwrap();
        assert!(settings.confirm);
        assert!(!settings.telemetry.consent_asked);

        // Only the telemetry is saved, the rest of the file is kept.
        let mut contents = fs::read_to_string(&path).unwrap();
        contents.push_str("\n[mirrors]\n\"https://github.com/\" = \"https://m.example.com/\"\n");
        fs::write(&path, contents).unwrap();
        settings.confirm = false;
        settings.telemetry_consent(true);
        settings.save_to_path(&path).unwrap();

        let settings = Settings::<RawMirror>::load_from_path(&path).unwrap();
        assert!(settings.confirm);
        assert!(settings.telemetry.enabled && settings.telemetry.consent_asked);
        assert_eq!(
            <(&str, &str)>::from(&settings.mirrors[0]),
            ("https://github.com/", "https://m.example.com/")
        );

        // The error has the line, not the text there.
        fs::write(&path, "confirm = true\n[mirrors]\n\"a\" = 1\n").unwrap();
        let err = Settings::<RawMirror>::load_from_path(&path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("on line 3"), "{err}");
        assert!(!err.contains("\"a\""), "{err}");

        // Nor a `TO` written as a string, like `BINSTALL_MIRRORS`.
        fs::write(&path, "mirrors = \"https://u:secret-p@m.example.com/\"\n").unwrap();
        let err = Settings::<RawMirror>::load_from_path(&path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("on line 1"), "{err}");
        assert!(!err.contains("secret-p"), "{err}");
    }
}
