//! A parser for netrc files (`~/.netrc`), which hold the login and password
//! of hosts for curl, git and other tools. It follows curl's.

use std::{cell::Cell, collections::HashMap, iter};

use binstalk_types::SecretString;
use compact_str::CompactString;
use miette::Diagnostic;
use thiserror::Error;

/// The tokens of a line of a netrc file, split at whitespace. One in double
/// quotes may have whitespace in it, and `\` in it escapes the next
/// character.
///
/// Each is a secret, since any of them may be a value.
fn line_tokens(line: &str) -> impl Iterator<Item = Result<SecretString, UnterminatedQuote>> + '_ {
    iter::successors(next_token(line), |(_, rest)| next_token(rest)).map(|(token, _)| token)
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

impl Netrc {
    /// Lines starting with `#` are comments, a value may be quoted and
    /// keywords are case-insensitive, as for curl, but no escape is mapped.
    ///
    /// It fails on a keyword it doesn't know, one without its value, a
    /// `login`, `password` or `account` outside a `machine` (before any, or
    /// after a `macdef`), and a quote without its end. A `#` after a value
    /// starts no comment, so it fails as an unknown keyword.
    pub fn parse(netrc: &str) -> Result<Self, NetrcError> {
        // The line where the macro being skipped ends, if any.
        let macro_end = &Cell::new(0);
        let mut tokens = netrc
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim_start().starts_with('#'))
            .flat_map(|(i, text)| {
                let line = i + 1;
                // Stops within a line too: a macro starts after `macdef`.
                line_tokens(text)
                    .take_while(move |_| i >= macro_end.get())
                    .map(move |token| {
                        token
                            .map(|token| (line, token))
                            .map_err(|UnterminatedQuote| NetrcError {
                                line,
                                reason: "unterminated quote",
                            })
                    })
            });

        let mut machines = HashMap::new();
        let mut machine = None;
        let mut login = None;
        let mut password = None;

        while let Some((line, mut key)) = tokens.next().transpose()? {
            let error = |reason| NetrcError { line, reason };
            // In place, which leaves no copy of a value read as a key.
            key.make_ascii_lowercase();
            match key.as_str() {
                // It comes after every `machine`.
                "default" => break,
                // A macro, for ftp, runs until a blank line, and ends the
                // `machine` before it, as for curl.
                "macdef" => {
                    macro_end.set(
                        netrc
                            .lines()
                            .skip(line)
                            .position(|text| text.trim().is_empty())
                            .map_or(usize::MAX, |n| line + n),
                    );
                    machine = None;
                    continue;
                }
                "machine" | "login" | "password" | "account" => (),
                _ => return Err(error("unknown keyword")),
            }
            let (_, value) = tokens.next().transpose()?.ok_or(error("missing value"))?;

            match (key.as_str(), &machine) {
                ("machine", _) => {
                    machine = Some(CompactString::from(value.to_ascii_lowercase()));
                    login = None;
                    password = None;
                }
                ("login", Some(_)) => login = Some(value),
                ("password", Some(_)) => password = Some(value),
                ("account", Some(_)) => (),
                _ => return Err(error("outside a `machine`")),
            }

            if let (Some(machine), Some(login), Some(password)) = (&machine, &login, &password) {
                // The first one of a name wins, as for curl.
                machines
                    .entry(machine.clone())
                    .or_insert_with(|| NetrcLogin {
                        login: login.clone(),
                        password: password.clone(),
                    });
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
}
