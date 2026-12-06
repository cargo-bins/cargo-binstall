//! binstall's settings, `binstall.toml` in the cargo home by default.

use std::{
    collections::BTreeMap,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub confirm: bool,
    pub install_path: Option<PathBuf>,
    pub track_installs: bool,
    pub continue_on_failure: bool,
    pub targets: Option<Vec<String>>,
    pub strategies: Vec<Strategy>,
    pub telemetry: Telemetry,
    /// A `[mirrors]` table of `FROM = TO`, see `--mirror`, as written: `TO`
    /// may hold credentials.
    #[serde(with = "mirrors_table", skip_serializing_if = "BTreeMap::is_empty")]
    pub mirrors: BTreeMap<CompactString, SecretString>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            confirm: true,
            install_path: None,
            track_installs: true,
            continue_on_failure: false,
            targets: None,
            strategies: vec![],
            telemetry: Telemetry::default(),
            mirrors: BTreeMap::new(),
        }
    }
}

/// The `TO`s of the mirrors, as secrets.
mod mirrors_table {
    use std::collections::BTreeMap;

    use binstalk_types::SecretString;
    use compact_str::CompactString;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        mirrors: &BTreeMap<CompactString, SecretString>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        mirrors
            .iter()
            .map(|(from, to)| (from, to.as_str()))
            .collect::<BTreeMap<_, _>>()
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<CompactString, SecretString>, D::Error> {
        Ok(
            BTreeMap::<CompactString, String>::deserialize(deserializer)?
                .into_iter()
                .map(|(from, to)| (from, SecretString::from_string(to)))
                .collect(),
        )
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

impl Settings {
    pub fn telemetry_consent(&mut self, enable: bool) {
        self.telemetry.consent_asked = true;
        self.telemetry.enabled = enable;
    }

    /// Loads the settings at `path`, creating the file with the default
    /// settings if there is none.
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let io_error = |source| SettingsError::Io {
            path: path.into(),
            source,
        };
        let parent = path
            .parent()
            .ok_or_else(|| SettingsError::NoParent { path: path.into() })?;
        fs::create_dir_all(parent).map_err(io_error)?;

        debug!(?path, "checking if settings file exists");
        if !path.exists() {
            debug!(?path, "trying to create new settings file");

            let mut tempfile = NamedTempFile::new_in(parent).map_err(io_error)?;
            let settings = Self::default();
            settings.write(tempfile.as_file_mut(), path)?;

            if tempfile.persist_noclobber(path).is_ok() {
                return Ok(settings);
            }
        }

        debug!(?path, "loading binstall settings");
        let mut file = File::open(path)
            .and_then(FileLock::new_shared)
            .map_err(io_error)?;
        let settings = Self::read_from_file(&mut file, path)?;

        debug!(?settings, "loaded binstall settings");
        Ok(settings)
    }

    /// Saves the telemetry settings to the file at `path`, keeping the rest
    /// of the file's settings as they are.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .append(false)
            .open(path)
            .and_then(FileLock::new_exclusive)
            .map_err(|source| SettingsError::Io {
                path: path.into(),
                source,
            })?;
        let mut settings = Self::read_from_file(&mut file, path)?;
        settings.telemetry = self.telemetry.clone();
        file.rewind().map_err(|source| SettingsError::Io {
            path: path.into(),
            source,
        })?;
        settings.write(&mut file, path)
    }

    fn write(&self, file: &mut File, path: &Path) -> Result<(), SettingsError> {
        // It may hold a mirror's credentials.
        let settings = Zeroizing::new(toml_edit::ser::to_string_pretty(self)?);
        file.write_all(settings.as_bytes())
            .and_then(|()| file.set_len(settings.len().try_into().unwrap()))
            .map_err(|source| SettingsError::Io {
                path: path.into(),
                source,
            })
    }

    fn read_from_file(file: &mut File, path: &Path) -> Result<Self, SettingsError> {
        let io_error = |source| SettingsError::Io {
            path: path.into(),
            source,
        };
        // It may hold a mirror's credentials, so it's zeroed. Sized for the
        // file so that it doesn't grow, which would leave copies behind.
        let len = file.metadata().map_err(io_error)?.len();
        let mut settings =
            Zeroizing::new(String::with_capacity(len.try_into().unwrap_or_default()));
        file.read_to_string(&mut settings).map_err(io_error)?;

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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binstall.toml");

        // Created with the defaults.
        let mut settings = Settings::load(&path).unwrap();
        assert!(settings.confirm);
        assert!(!settings.telemetry.consent_asked);

        // Only the telemetry is saved, the rest of the file is kept.
        let mut contents = fs::read_to_string(&path).unwrap();
        contents.push_str("\n[mirrors]\n\"https://github.com/\" = \"https://m.example.com/\"\n");
        fs::write(&path, contents).unwrap();
        settings.confirm = false;
        settings.telemetry_consent(true);
        settings.save(&path).unwrap();

        let settings = Settings::load(&path).unwrap();
        assert!(settings.confirm);
        assert!(settings.telemetry.enabled && settings.telemetry.consent_asked);
        assert_eq!(
            settings.mirrors["https://github.com/"].as_str(),
            "https://m.example.com/"
        );

        // The error has the line, not the text there.
        fs::write(&path, "confirm = true\n[mirrors]\n\"a\" = 1\n").unwrap();
        let err = Settings::load(&path).unwrap_err().to_string();
        assert!(err.contains("on line 3"), "{err}");
        assert!(!err.contains("\"a\""), "{err}");
    }
}
