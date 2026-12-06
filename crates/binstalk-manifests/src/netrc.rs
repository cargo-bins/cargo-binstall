//! A parser for netrc files (`~/.netrc`), which hold the login and password
//! of hosts for curl, git and other tools. It follows curl's.

use std::{
    collections::HashMap,
    env, fs, io, iter,
    path::{Path, PathBuf},
    str::{self, Lines, Utf8Error},
};

use binstalk_types::SecretString;
use compact_str::CompactString;
use miette::Diagnostic;
use thiserror::Error;
use zeroize::Zeroizing;

/// The tokens of a netrc file with their line numbers, split at whitespace,
/// skipping lines starting with `#`. One in double quotes may have
/// whitespace in it, and `\` in it escapes the next character.
///
/// Each is a secret, since any of them may be a value.
struct Tokens<'a> {
    lines: iter::Enumerate<Lines<'a>>,
    /// The number of the line being read.
    line: usize,
    /// What is left of that line.
    rest: &'a str,
}

impl<'a> Tokens<'a> {
    fn new(netrc: &'a str) -> Self {
        Self {
            lines: netrc.lines().enumerate(),
            line: 0,
            rest: "",
        }
    }

    /// Skips a macro: the rest of the line, and the lines up to a blank
    /// one.
    fn skip_macro(&mut self) {
        self.rest = "";
        self.lines.find(|(_, text)| text.trim().is_empty());
    }
}

impl Iterator for Tokens<'_> {
    type Item = Result<(usize, SecretString), NetrcError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((token, rest)) = next_token(self.rest) {
                self.rest = rest;
                let line = self.line;
                return Some(match token {
                    Ok(token) => Ok((line, token)),
                    Err(UnterminatedQuote) => Err(NetrcError {
                        line,
                        reason: "unterminated quote",
                    }),
                });
            }
            let (i, text) = self.lines.next()?;
            self.line = i + 1;
            self.rest = if text.trim_start().starts_with('#') {
                ""
            } else {
                text
            };
        }
    }
}

/// A quoted token without its closing quote.
struct UnterminatedQuote;

/// The first token of `line`, and the rest of the line after it.
fn next_token(line: &str) -> Option<(Result<SecretString, UnterminatedQuote>, &str)> {
    let line = line.trim_start();
    if line.is_empty() {
        return None;
    }
    let Some(quoted) = line.strip_prefix('"') else {
        let (token, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        return Some((Ok(SecretString::from_string(token.into())), rest));
    };

    let Some((end, ..)) = unescape(quoted).find(|&(_, c, escaped)| c == '"' && !escaped) else {
        // Nothing after it is read.
        return Some((Err(UnterminatedQuote), ""));
    };
    // Large enough not to grow, which would leave a copy of a secret behind.
    let mut token = SecretString::from_string(String::with_capacity(end));
    token.extend(unescape(&quoted[..end]).map(|(_, c, _)| c));
    Some((Ok(token), &quoted[end + 1..]))
}

/// The characters of a quoted token with their positions: each `\` is
/// dropped, and the character after it is marked as escaped.
fn unescape(quoted: &str) -> impl Iterator<Item = (usize, char, bool)> + '_ {
    let mut chars = quoted.char_indices();
    iter::from_fn(move || match chars.next()? {
        (_, '\\') => chars.next().map(|(i, c)| (i, c, true)),
        (i, c) => Some((i, c, false)),
    })
}

/// A keyword of a netrc file with its value.
enum Entry {
    /// In lower case: host names are case-insensitive.
    Machine(CompactString),
    Login(SecretString),
    Password(SecretString),
    Account,
    /// A macro, for ftp, which runs until a blank line and ends the
    /// `machine` before it, as for curl.
    Macdef,
}

/// The entries of a netrc file with their line numbers, up to `default`,
/// which comes after every `machine`.
struct Entries<'a>(Tokens<'a>);

impl Entries<'_> {
    fn next_entry(&mut self) -> Result<Option<(usize, Entry)>, NetrcError> {
        let Some((line, mut key)) = self.0.next().transpose()? else {
            return Ok(None);
        };
        let error = |reason| NetrcError { line, reason };

        // In place, which leaves no copy of a value read as a key.
        key.make_ascii_lowercase();
        let entry: fn(SecretString) -> Entry = match key.as_str() {
            "default" => {
                // Nothing after it is read, on a later call either.
                self.0 = Tokens::new("");
                return Ok(None);
            }
            "macdef" => {
                self.0.skip_macro();
                return Ok(Some((line, Entry::Macdef)));
            }
            "machine" => |value| Entry::Machine(value.to_ascii_lowercase().into()),
            "login" => Entry::Login,
            "password" => Entry::Password,
            "account" => |_| Entry::Account,
            _ => return Err(error("unknown keyword")),
        };
        let (_, value) = self.0.next().transpose()?.ok_or(error("missing value"))?;

        Ok(Some((line, entry(value))))
    }
}

impl Iterator for Entries<'_> {
    type Item = Result<(usize, Entry), NetrcError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry().transpose()
    }
}

/// The `machine`s of a netrc file that have a `login` and a `password`, by
/// their name in lower case: host names are case-insensitive.
///
/// `default` is not kept: it would send its credentials to any host.
#[derive(Debug, Default)]
pub struct Netrc(HashMap<CompactString, NetrcLogin>);

/// Both are secrets: a token is commonly passed as either of them.
#[derive(Debug)]
pub struct NetrcLogin {
    pub login: SecretString,
    pub password: SecretString,
}

/// Why a netrc file is invalid. Only the line is given, since the token
/// may be a secret.
#[derive(Debug, Diagnostic, Error)]
#[error("{reason} on line {line}")]
pub struct NetrcError {
    line: usize,
    reason: &'static str,
}

/// Why a netrc file could not be loaded.
#[derive(Debug, Diagnostic, Error)]
#[non_exhaustive]
pub enum NetrcLoadError {
    #[error("Failed to read {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// Only where it is: the text may be a secret.
    #[error("{} is not UTF-8: {source}", path.display())]
    Utf8 { path: PathBuf, source: Utf8Error },

    #[error("{} is invalid: {source}", path.display())]
    Invalid { path: PathBuf, source: NetrcError },
}

impl Netrc {
    /// Reads and parses the netrc file where curl looks for it, empty if
    /// there is none.
    pub fn load() -> Result<Self, NetrcLoadError> {
        Self::default_path().map_or_else(|| Ok(Self::default()), Self::load_from_path)
    }

    /// Where curl looks for the netrc file: `$NETRC`, or else `~/.netrc`
    /// (`~/_netrc` on Windows if there is no `~/.netrc`).
    pub fn default_path() -> Option<PathBuf> {
        if let Some(path) = env::var_os("NETRC") {
            return Some(path.into());
        }

        let home = env::home_dir()?;
        let netrc = home.join(".netrc");
        if cfg!(windows) && !netrc.exists() {
            Some(home.join("_netrc"))
        } else {
            Some(netrc)
        }
    }

    /// Reads and parses the netrc file at `path`, empty if there is none.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, NetrcLoadError> {
        let path = path.as_ref();
        // It holds the passwords of other hosts too, so it is read as bytes
        // that are zeroed even if they are not UTF-8. Best effort: one of
        // unknown size, such as a pipe, grows and leaves copies behind.
        let netrc = match fs::read(path) {
            Ok(netrc) => Zeroizing::new(netrc),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(NetrcLoadError::Io {
                    path: path.into(),
                    source,
                });
            }
        };
        let netrc = str::from_utf8(&netrc).map_err(|source| NetrcLoadError::Utf8 {
            path: path.into(),
            source,
        })?;
        Self::parse(netrc).map_err(|source| NetrcLoadError::Invalid {
            path: path.into(),
            source,
        })
    }

    /// Lines starting with `#` are comments, a value may be quoted and
    /// keywords are case-insensitive, as for curl, but no escape is mapped.
    ///
    /// It fails on a keyword it doesn't know, one without its value, a
    /// `login`, `password` or `account` outside a `machine` (before any, or
    /// after a `macdef`), and a quote without its end. A `#` after a value
    /// starts no comment, so it fails as an unknown keyword.
    pub fn parse(netrc: &str) -> Result<Self, NetrcError> {
        let mut machines = HashMap::new();
        let mut machine = None;
        let mut login = None;
        let mut password = None;

        for entry in Entries(Tokens::new(netrc)) {
            let (line, entry) = entry?;
            match (entry, &machine) {
                (Entry::Machine(name), _) => {
                    machine = Some(name);
                    login = None;
                    password = None;
                }
                (Entry::Macdef, _) => machine = None,
                (Entry::Login(value), Some(_)) => login = Some(value),
                (Entry::Password(value), Some(_)) => password = Some(value),
                (Entry::Account, Some(_)) => (),
                (_, None) => {
                    return Err(NetrcError {
                        line,
                        reason: "outside a `machine`",
                    });
                }
            }

            if let (Some(machine), Some(_), Some(_)) = (&machine, &login, &password)
                && let (Some(login), Some(password)) = (login.take(), password.take())
            {
                // The first one of a name wins, as for curl.
                machines
                    .entry(machine.clone())
                    .or_insert(NetrcLogin { login, password });
            }
        }

        Ok(Self(machines))
    }

    /// The login of the first `machine` `host`, in lower case as
    /// `Url::host_str` gives it.
    pub fn login(&self, host: &str) -> Option<&NetrcLogin> {
        self.0.get(host)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn netrc_login(netrc: &str, host: &str) -> Option<(String, String)> {
        Netrc::parse(netrc)
            .unwrap()
            .login(host)
            .map(|login| (login.login.to_string(), login.password.to_string()))
    }

    fn some(login: &str, password: &str) -> Option<(String, String)> {
        Some((login.to_owned(), password.to_owned()))
    }

    #[test]
    fn netrc_login_finds_machine() {
        let netrc = "
            machine github.com login gh password ghp_x
            machine artifactory.example.com
                login user
                password p@ss
            default login anonymous password me@example.com
        ";

        assert_eq!(
            netrc_login(netrc, "artifactory.example.com"),
            some("user", "p@ss")
        );
        assert_eq!(netrc_login(netrc, "github.com"), some("gh", "ghp_x"));
        // Not `default`.
        assert_eq!(netrc_login(netrc, "other.example.com"), None);
        assert_eq!(
            netrc_login("machine a.example.com login x password y", "b.example.com"),
            None
        );
        // Only one with both a login and a password.
        assert_eq!(
            netrc_login("machine a.example.com login x", "a.example.com"),
            None
        );
        // Comments are skipped.
        assert_eq!(
            netrc_login(
                "# machine a login old password old\nmachine a password new login new",
                "a"
            ),
            some("new", "new")
        );
        // Quoted values, as curl takes them, don't shift the ones after.
        let quoted = r#"
            machine a.example.com login "u s" password "p \"w\" \\"
            machine b.example.com login b password "p w"
        "#;
        assert_eq!(
            netrc_login(quoted, "a.example.com"),
            some("u s", r#"p "w" \"#)
        );
        assert_eq!(netrc_login(quoted, "b.example.com"), some("b", "p w"));
        assert_eq!(
            netrc_login("machine a login a password \"\"", "a"),
            some("a", "")
        );
        // The first `machine` of a name wins, whatever its case.
        assert_eq!(
            netrc_login(
                "machine A.example.com login a password a\nmachine a.example.com login b password b",
                "a.example.com"
            ),
            some("a", "a")
        );
        // A macro runs until an empty or blank line, even if it reads like
        // keywords, and its name is optional.
        let macdef = "
            machine a.example.com login a password a
            macdef init machine d.example.com login d password d
            machine c.example.com login c password c
            \x20
            MACHINE b.example.com Login b PASSWORD b
            macdef
            machine e.example.com login e password e
        ";
        assert_eq!(netrc_login(macdef, "a.example.com"), some("a", "a"));
        assert_eq!(netrc_login(macdef, "b.example.com"), some("b", "b"));
        assert_eq!(netrc_login(macdef, "c.example.com"), None);
        assert_eq!(netrc_login(macdef, "d.example.com"), None);
        assert_eq!(netrc_login(macdef, "e.example.com"), None);
        // Without a blank line, it runs to the end.
        assert_eq!(
            netrc_login("macdef\nmachine a login a password a", "a"),
            None
        );
        // A `machine` named like a keyword is still matched by name only.
        assert_eq!(
            netrc_login("machine login login x password y account z", "login"),
            some("x", "y")
        );
        // Secrets stay out of `Debug`.
        assert!(!format!("{:?}", Netrc::parse(netrc)).contains("ghp_x"));
    }

    #[test]
    fn invalid_netrc_is_rejected() {
        for (netrc, expected) in [
            (
                "machine a login a password \"p w\nmachine b login b password b",
                "unterminated quote on line 1",
            ),
            ("machine a login a password", "missing value on line 1"),
            ("login a password a", "outside a `machine` on line 1"),
            // A macro ends the `machine` before it.
            (
                "machine a login a\nmacdef init\ncd /pub\n\npassword secret",
                "outside a `machine` on line 5",
            ),
            (
                "machine a\nlogin a pasword secret",
                "unknown keyword on line 2",
            ),
            // A value with a space, unquoted, shifts the ones after.
            (
                "machine a login a password p w",
                "unknown keyword on line 1",
            ),
        ] {
            let err = Netrc::parse(netrc).unwrap_err().to_string();
            assert_eq!(err, expected, "{netrc}");
        }
    }

    #[test]
    fn load_from_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".netrc");
        assert!(Netrc::load_from_path(&path).unwrap().0.is_empty());

        fs::write(&path, "machine a login a password secret-p junk").unwrap();
        let err = Netrc::load_from_path(&path).unwrap_err().to_string();
        assert_eq!(
            err,
            format!("{} is invalid: unknown keyword on line 1", path.display())
        );

        // Only where it fails, not the bytes.
        fs::write(&path, b"machine a password \xff").unwrap();
        let err = Netrc::load_from_path(&path).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "{} is not UTF-8: invalid utf-8 sequence of 1 bytes from index 19",
                path.display()
            )
        );
    }
}
