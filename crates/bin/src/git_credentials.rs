use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

use binstalk_types::fs::Fs;
use percent_encoding::percent_decode_str;
use zeroize::Zeroizing;

pub fn try_from_home(fs: &dyn Fs) -> Option<Zeroizing<Box<str>>> {
    credential_files(env::home_dir(), env::var_os("XDG_CONFIG_HOME"))
        .into_iter()
        .flatten()
        .find_map(|path| from_file(fs, &path))
}

/// The files `git credential-store` reads by default, in the same order.
fn credential_files(
    home: Option<PathBuf>,
    xdg_config_home: Option<OsString>,
) -> [Option<PathBuf>; 2] {
    let config = match xdg_config_home {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => home.as_ref().map(|home| home.join(".config")),
    };
    [
        home.map(|home| home.join(".git-credentials")),
        config.map(|config| config.join("git/credentials")),
    ]
}

fn from_file(fs: &dyn Fs, path: &Path) -> Option<Zeroizing<Box<str>>> {
    let credentials = Zeroizing::new(fs.read(path).ok()?);
    str::from_utf8(&credentials)
        .ok()?
        .lines()
        .find_map(from_line)
}

fn from_line(line: &str) -> Option<Zeroizing<Box<str>>> {
    let cred = line
        .trim()
        .strip_prefix("https://")?
        .strip_suffix("@github.com")?;

    let (_, password) = cred.split_once(':')?;
    // git percent-encodes it. Never longer decoded, so `extend` leaves no
    // copy behind.
    let mut decoded = Zeroizing::new(Vec::with_capacity(password.len()));
    decoded.extend(percent_decode_str(password));
    Some(Zeroizing::new(str::from_utf8(&decoded).ok()?.into()))
}

#[cfg(test)]
mod test {
    use super::*;

    const GIT_CREDENTIALS_TEST_CASES: &[(&str, Option<&str>)] = &[
        // Success
        ("https://NobodyXu:gho_asdc@github.com", Some("gho_asdc")),
        (
            "https://NobodyXu:gho_asdc12dz@github.com",
            Some("gho_asdc12dz"),
        ),
        ("https://NobodyXu:a%2fb%3Ac@github.com", Some("a/b:c")),
        // Failure
        ("http://NobodyXu:gho_asdc@github.com", None),
        ("https://NobodyXu:gho_asdc@gitlab.com", None),
        ("https://NobodyXugho_asdc@github.com", None),
        // Not UTF-8
        ("https://NobodyXu:%ff@github.com", None),
    ];

    #[test]
    fn test_extract_from_line() {
        GIT_CREDENTIALS_TEST_CASES.iter().for_each(|(line, res)| {
            assert_eq!(from_line(line).as_ref().map(|token| &***token), *res);
        })
    }

    #[test]
    fn test_credential_files() {
        let files = |home: Option<&str>, config: Option<&str>| {
            credential_files(home.map(Into::into), config.map(Into::into))
                .map(|path| path.map(|path| path.to_str().unwrap().replace('\\', "/")))
        };
        let some = |path: &str| Some(path.to_owned());

        let default = [
            some("h/.git-credentials"),
            some("h/.config/git/credentials"),
        ];
        assert_eq!(files(Some("h"), None), default);
        assert_eq!(files(Some("h"), Some("")), default);
        assert_eq!(
            files(Some("h"), Some("c")),
            [some("h/.git-credentials"), some("c/git/credentials")]
        );
        assert_eq!(files(None, Some("c")), [None, some("c/git/credentials")]);
        assert_eq!(files(None, None), [None, None]);
    }
}
