//! A parser for netrc files (`~/.netrc`), which hold the login and password
//! of hosts for curl, git and other tools. It follows curl's.

use std::{
    collections::HashMap,
    env, fs, io, iter,
    path::{Path, PathBuf},
    str::{self, Utf8Error},
};

use binstalk_types::SecretString;
use compact_str::CompactString;
use miette::Diagnostic;
use thiserror::Error;
use winnow::{
    ModalResult, Parser,
    combinator::{alt, cut_err, fail, opt, preceded, repeat, terminated},
    error::StrContext,
    token::{none_of, rest, take_till, take_while},
};
use zeroize::Zeroizing;

/// A `machine` with its login, if it has a `login` and a `password`, else
/// `None`, as for anything else at the top of a netrc file.
fn item(input: &mut &str) -> ModalResult<Option<(CompactString, NetrcLogin)>> {
    match keyword(token(input)?) {
        Some(Keyword::Machine) => machine(input),
        Some(Keyword::Macdef) => skip_macro(input).map(|()| None),
        // It comes after every `machine`, so the rest of the file is skipped
        // without being parsed.
        Some(Keyword::Default) => rest.map(|_| None).parse_next(input),
        // Outside a `machine`, before any or after a macro.
        Some(Keyword::Login | Keyword::Password | Keyword::Account) => value(input).map(|_| None),
        // Junk, skipped as by curl.
        None => Ok(None),
    }
}

/// A `machine`, from its name on. Within one, the last `login` and
/// `password` win, as for curl.
fn machine(input: &mut &str) -> ModalResult<Option<(CompactString, NetrcLogin)>> {
    let Some(name) = value(input)? else {
        return Ok(None);
    };
    // Host names are case-insensitive.
    let name = name
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .collect::<CompactString>();
    let (login, password) = repeat(0.., preceded(gap, field))
        .fold(
            || (None, None),
            |(login, password), field| match field {
                Field::Login(login) => (Some(login), password),
                Field::Password(password) => (login, Some(password)),
                Field::Other => (login, password),
            },
        )
        .parse_next(input)?;

    Ok(login
        .zip(password)
        .map(|(login, password)| (name, NetrcLogin { login, password })))
}

enum Field {
    Login(SecretString),
    Password(SecretString),
    /// An `account`, or junk.
    Other,
}

/// A keyword of a `machine` with its value, or junk. `machine`, `macdef`
/// and `default` end the `machine`.
fn field(input: &mut &str) -> ModalResult<Field> {
    let to_field: fn(Token<'_>) -> Field = match keyword(token(input)?) {
        Some(Keyword::Login) => |login| Field::Login(login.to_secret()),
        Some(Keyword::Password) => |password| Field::Password(password.to_secret()),
        Some(Keyword::Account) => |_| Field::Other,
        Some(Keyword::Machine | Keyword::Macdef | Keyword::Default) => return fail(input),
        None => return Ok(Field::Other),
    };
    Ok(value(input)?.map_or(Field::Other, to_field))
}

/// A macro, for ftp, after `macdef`: the rest of the line, and the lines up
/// to a blank one, as for curl.
fn skip_macro(input: &mut &str) -> ModalResult<()> {
    let line = || take_till(0.., '\n');
    (
        line(),
        repeat::<_, _, (), _, _>(
            0..,
            preceded('\n', line()).verify(|line: &str| !line.trim_matches(BLANKS).is_empty()),
        ),
    )
        .void()
        .parse_next(input)
}

#[derive(Clone, Copy)]
enum Keyword {
    Machine,
    Login,
    Password,
    Account,
    Macdef,
    Default,
}

/// The keyword a token is, case-insensitively. A quoted token is never one,
/// as for curl.
fn keyword(token: Token<'_>) -> Option<Keyword> {
    if token.quoted {
        return None;
    }
    [
        ("machine", Keyword::Machine),
        ("login", Keyword::Login),
        ("password", Keyword::Password),
        ("account", Keyword::Account),
        ("macdef", Keyword::Macdef),
        ("default", Keyword::Default),
    ]
    .into_iter()
    .find(|(name, _)| token.text.eq_ignore_ascii_case(name))
    .map(|(_, keyword)| keyword)
}

/// The token after a keyword, which only the end of the file can lack.
fn value<'a>(input: &mut &'a str) -> ModalResult<Option<Token<'a>>> {
    opt(preceded(gap, token)).parse_next(input)
}

/// A token as written in the file: up to a blank, or in double quotes, in
/// which it may have blanks, and `\` escapes the next character.
///
/// A quoted token ends on its line. curl lets one go on to the next lines,
/// but without their comments and leading blanks, which it strips from the
/// file first; such a file is rejected here.
#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    quoted: bool,
}

impl Token<'_> {
    /// Its characters, with the escapes of a quoted one taken out: `\n`,
    /// `\r` and `\t` are mapped as by curl, and any other character stands
    /// for itself.
    fn chars(self) -> impl Iterator<Item = char> {
        let mut chars = self.text.chars();
        iter::from_fn(move || match chars.next()? {
            '\\' if self.quoted => chars.next().map(|c| match c {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c => c,
            }),
            c => Some(c),
        })
    }

    /// The token as a secret, for a value that may be one.
    fn to_secret(self) -> SecretString {
        if !self.quoted || !self.text.contains('\\') {
            return SecretString::from_string(self.text.into());
        }
        // Large enough not to grow, which would leave a copy of a secret
        // behind.
        let mut secret = SecretString::from_string(String::with_capacity(self.text.len()));
        secret.extend(self.chars());
        secret
    }
}

fn token<'a>(input: &mut &'a str) -> ModalResult<Token<'a>> {
    let quoted = repeat::<_, _, (), _, _>(
        0..,
        alt((
            none_of(['"', '\\', '\n']).void(),
            ('\\', none_of('\n')).void(),
        )),
    )
    .take();

    alt((
        preceded(
            '"',
            cut_err(terminated(quoted, '"')).context(StrContext::Label("unterminated quote")),
        )
        .map(|text| Token { text, quoted: true }),
        take_till(1.., BLANKS).map(|text| Token {
            text,
            quoted: false,
        }),
    ))
    .parse_next(input)
}

/// Blanks, with the lines starting with `#` in them, which are comments.
fn gap(input: &mut &str) -> ModalResult<()> {
    (blanks, repeat::<_, _, (), _, _>(0.., ('\n', line_start)))
        .void()
        .parse_next(input)
}

/// The blanks at the start of a line, and the line if it is a comment.
fn line_start(input: &mut &str) -> ModalResult<()> {
    (blanks, opt(('#', take_till(0.., '\n'))))
        .void()
        .parse_next(input)
}

/// What separates tokens, as for curl: any other character, such as a
/// no-break space, is part of one. `\n` is last, for [`blanks`].
const BLANKS: [char; 4] = [' ', '\t', '\r', '\n'];

/// The blanks up to the end of the line.
fn blanks<'a>(input: &mut &'a str) -> ModalResult<&'a str> {
    take_while(0.., &BLANKS[..3]).parse_next(input)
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

    /// As for curl, lines starting with `#` are comments, a value may be
    /// quoted, keywords are case-insensitive, and tokens it doesn't know are
    /// skipped, as are a `login`, `password` or `account` outside a
    /// `machine` (before any, or after a `macdef`). So an unquoted value with
    /// a space is cut at it, and the rest of it is skipped.
    ///
    /// It fails only on a quote without its end on its line.
    ///
    /// ```text
    /// netrc = line_start gap (item gap)*
    /// item  = "machine" value (gap field)* | "macdef" macro | "default" rest
    ///       | field
    /// field = ("login" | "password" | "account") value | junk
    /// ```
    pub fn parse(netrc: &str) -> Result<Self, NetrcError> {
        preceded(
            (line_start, gap),
            repeat(0.., terminated(item, gap)).fold(HashMap::new, |mut machines, item| {
                if let Some((name, login)) = item {
                    // The first one of a name with both a `login` and a
                    // `password` wins.
                    machines.entry(name).or_insert(login);
                }
                machines
            }),
        )
        .parse(netrc)
        .map(Self)
        .map_err(|err| NetrcError {
            line: netrc[..err.offset()].matches('\n').count() + 1,
            reason: err
                .inner()
                .context()
                .find_map(|context| match context {
                    StrContext::Label(reason) => Some(*reason),
                    _ => None,
                })
                // Never reached: an item fails with a reason or takes a
                // token, so the end of the file is always found.
                .unwrap_or("syntax error"),
        })
    }

    /// The login of the first `machine` `host`, whatever its case. An IPv6
    /// address is looked up without its brackets, as for curl.
    pub fn login(&self, host: &str) -> Option<&NetrcLogin> {
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        self.0.get(host.to_ascii_lowercase().as_str())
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
        assert_eq!(netrc_login(netrc, "GitHub.com"), some("gh", "ghp_x"));
        assert_eq!(
            netrc_login("machine ::1 login l password p", "[::1]"),
            some("l", "p")
        );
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
        // Within it, the last `login` and `password` win.
        assert_eq!(
            netrc_login("machine a login a password a login b password b", "a"),
            some("b", "b")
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
    fn junk_is_skipped() {
        for (netrc, expected) in [
            // A comment after a value.
            ("machine a login a password p # work", some("a", "p")),
            // A value with a space, unquoted, is cut at it.
            ("machine a login a password p w", some("a", "p")),
            // Junk doesn't end a `machine`.
            ("machine a junk login a x password p", some("a", "p")),
            ("machine a\nlogin a pasword secret", None),
            // Nor is a quoted token a keyword.
            ("\"machine\" a login a password p", None),
            ("machine a login a \"password\" p", None),
            // Outside a `machine`, before any or after a macro.
            (
                "login a password p\nmachine a login b password q",
                some("b", "q"),
            ),
            (
                "machine a login a\nmacdef init\ncd /pub\n\npassword secret",
                None,
            ),
            // Values missing at the end of the file.
            ("machine a login a password", None),
            ("machine", None),
        ] {
            assert_eq!(netrc_login(netrc, "a"), expected, "{netrc}");
        }
    }

    #[test]
    fn quoted_values_as_curl() {
        // `\n`, `\r` and `\t` are mapped.
        assert_eq!(
            netrc_login("machine a login \"l\\tm\" password \"p\\n\\rq\\x\"", "a"),
            some("l\tm", "p\n\rqx")
        );
        // Only blanks split tokens, CR too.
        assert_eq!(
            netrc_login("machine a login l password p\u{a0}w", "a"),
            some("l", "p\u{a0}w")
        );
        assert_eq!(
            netrc_login("machine a\r\nlogin l\r\npassword p\r\n", "a"),
            some("l", "p")
        );
    }

    #[test]
    fn unterminated_quote_is_rejected() {
        // A newline ends it, so the error is on its line.
        let err = Netrc::parse("machine a login a password \"p w\nmachine b login b password b")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "unterminated quote on line 1");
        // Nor can `\` escape it.
        let err = Netrc::parse("machine a\nlogin a password \"p\\\nw\"")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "unterminated quote on line 2");
    }

    #[test]
    fn load_from_path() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join(".netrc");
        assert!(Netrc::load_from_path(&path).unwrap().0.is_empty());

        fs::write(&path, "machine a login a password \"secret-p").unwrap();
        let err = Netrc::load_from_path(&path).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "{} is invalid: unterminated quote on line 1",
                path.display()
            )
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
