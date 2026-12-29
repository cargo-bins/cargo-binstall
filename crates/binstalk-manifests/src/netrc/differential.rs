//! The netrc parser against curl's, on random netrc files: what curl finds
//! for a host, with a login and a password, in a `machine`, is found here
//! too, and what curl doesn't find isn't.

use super::Netrc;

/// A transcription of curl 8.24.0's `lib/netrc.c` (without a user in the
/// url), line by line where it can be, with the same names, but for what is
/// meant to differ here, marked `Changed`.
///
/// curl's notice, which comes with it:
///
/// Copyright (c) 1996 - 2026, Daniel Stenberg, <daniel@haxx.se>, and many
/// contributors, see the THANKS file.
///
/// All rights reserved.
///
/// Permission to use, copy, modify, and distribute this software for any
/// purpose with or without fee is hereby granted, provided that the above
/// copyright notice and this permission notice appear in all copies.
///
/// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
/// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
/// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF THIRD PARTY
/// RIGHTS. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR
/// ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
/// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
/// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
///
/// Except as contained in this notice, the name of a copyright holder shall
/// not be used in advertising or otherwise to promote the sale, use or other
/// dealings in this Software without prior written authorization of the
/// copyright holder.
mod curl {
    /// `file2memory`: every line ends with a newline, and loses its leading
    /// blanks, and a line starting with `#` is left out.
    pub(super) fn file2memory(netrc: &str) -> Vec<u8> {
        let mut filebuf = Vec::new();
        for line in netrc.split_inclusive('\n') {
            let line = line.trim_start_matches([' ', '\t']);
            if line.starts_with('#') {
                continue;
            }
            filebuf.extend_from_slice(line.as_bytes());
            if !line.ends_with('\n') {
                filebuf.push(b'\n');
            }
        }
        filebuf
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Token {
        Eof,
        Literal,
        Machine,
        Default,
        Account,
        Login,
        Passwd,
        Macdef,
        Junk,
    }

    struct Lexer<'a> {
        content: &'a [u8],
        pos: usize,
        literal: Vec<u8>,
        token: Token,
        pushed: bool,
    }

    /// Its NUL at the end.
    fn at(content: &[u8], i: usize) -> u8 {
        content.get(i).copied().unwrap_or(0)
    }

    fn is_blank(c: u8) -> bool {
        c == b' ' || c == b'\t'
    }

    impl Lexer<'_> {
        fn skip_blanks(&mut self) {
            let mut s = self.pos;
            while at(self.content, s) != 0 {
                while is_blank(at(self.content, s)) {
                    s += 1;
                }
                while at(self.content, s) == b'\r' {
                    s += 1;
                }
                if at(self.content, s) == b'\n' {
                    s += 1;
                } else {
                    break;
                }
            }
            self.pos = s;
        }

        fn skip_to_empty_line(&mut self) {
            let mut s = self.pos;
            while at(self.content, s) != 0 {
                if at(self.content, s) == b'\r' {
                    s += 1;
                } else if at(self.content, s) == b'\n' {
                    s += 1;
                    while at(self.content, s) == b'\r' {
                        s += 1;
                    }
                    if at(self.content, s) == b'\n' {
                        break;
                    }
                } else {
                    s += 1;
                }
            }
            self.pos = s;
        }

        /// Err for a quote without its end.
        fn quoted(&mut self) -> Result<(), ()> {
            let mut s = self.pos + 1;
            let mut escape = false;
            let mut rc = Err(());
            while at(self.content, s) != 0 {
                let mut c = at(self.content, s);
                if c == b'\n' {
                    // Changed: curl lets a quote go on to the next lines.
                    break;
                }
                if escape {
                    escape = false;
                    c = match c {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        c => c,
                    };
                } else if c == b'\\' {
                    escape = true;
                    s += 1;
                    continue;
                } else if c == b'"' {
                    s += 1;
                    rc = Ok(());
                    break;
                }
                self.literal.push(c);
                s += 1;
            }
            self.pos = s;
            rc
        }

        fn next(&mut self, want_literal: bool) -> Result<(), ()> {
            if self.pushed {
                self.pushed = false;
                return Ok(());
            }
            self.literal.clear();
            self.skip_blanks();
            let mut s = self.pos;
            let mut rc = Ok(());
            match at(self.content, s) {
                0 => self.token = Token::Eof,
                b'"' => {
                    rc = self.quoted();
                    self.token = Token::Literal;
                    s = self.pos;
                }
                _ => {
                    let start = s;
                    while !matches!(at(self.content, s), 0 | b' ' | b'\t' | b'\r' | b'\n') {
                        s += 1;
                    }
                    let word = &self.content[start..s];
                    if word.is_empty() {
                        rc = Err(());
                    }
                    if want_literal {
                        self.token = Token::Literal;
                        self.literal.extend_from_slice(word);
                        // The result of adding to the literal replaces the
                        // error of an empty word.
                        rc = Ok(());
                    } else {
                        self.token = [
                            (&b"machine"[..], Token::Machine),
                            (b"default", Token::Default),
                            (b"account", Token::Account),
                            (b"login", Token::Login),
                            (b"password", Token::Passwd),
                            (b"macdef", Token::Macdef),
                        ]
                        .into_iter()
                        .find(|(keyword, _)| word.eq_ignore_ascii_case(keyword))
                        .map_or(Token::Junk, |(_, token)| token);
                    }
                }
            }
            self.pos = s;
            rc
        }
    }

    struct Scanner<'a> {
        lexer: Lexer<'a>,
        hostname: &'a str,
        login: Option<Vec<u8>>,
        passwd: Option<Vec<u8>>,
        matches_host: bool,
        found: Option<(String, String)>,
    }

    enum Dest {
        Login,
        Passwd,
        None,
    }

    impl Scanner<'_> {
        fn reset(&mut self) {
            self.login = None;
            self.passwd = None;
            self.matches_host = false;
        }

        fn literal(&mut self, dest: Dest) -> Result<(), ()> {
            self.lexer.next(true)?;
            if self.lexer.token == Token::Literal {
                if self.matches_host {
                    let literal = Some(self.lexer.literal.clone());
                    match dest {
                        Dest::Login => self.login = literal,
                        Dest::Passwd => self.passwd = literal,
                        Dest::None => (),
                    }
                }
            } else {
                self.lexer.pushed = true;
            }
            Ok(())
        }

        fn end_entry(&mut self) {
            // Changed: curl takes an entry with only one of them too.
            // `matches_host` is implied: they are only set if it is.
            if let (Some(login), Some(passwd)) = (self.login.take(), self.passwd.take()) {
                let string = |value| String::from_utf8(value).unwrap();
                self.found = Some((string(login), string(passwd)));
            }
            self.reset();
        }
    }

    /// Err for a quote without its end, if it is read before the host is found.
    pub(super) fn scan(content: &[u8], hostname: &str) -> Result<Option<(String, String)>, ()> {
        let mut sc = Scanner {
            lexer: Lexer {
                content,
                pos: 0,
                literal: Vec::new(),
                token: Token::Eof,
                pushed: false,
            },
            hostname,
            login: None,
            passwd: None,
            matches_host: false,
            found: None,
        };
        while sc.found.is_none() {
            sc.lexer.next(false)?;
            if matches!(
                sc.lexer.token,
                Token::Eof | Token::Machine | Token::Default | Token::Macdef
            ) {
                sc.end_entry();
                if sc.found.is_some() {
                    break;
                }
            }
            match sc.lexer.token {
                // Changed: curl uses `default` for any host.
                Token::Eof | Token::Default => break,
                Token::Machine => {
                    sc.lexer.next(true)?;
                    if sc.lexer.token == Token::Literal {
                        sc.matches_host = sc
                            .hostname
                            .as_bytes()
                            .eq_ignore_ascii_case(&sc.lexer.literal);
                    } else {
                        sc.matches_host = false;
                        sc.lexer.pushed = true;
                    }
                }
                Token::Account => sc.literal(Dest::None)?,
                Token::Login => sc.literal(Dest::Login)?,
                Token::Passwd => sc.literal(Dest::Passwd)?,
                Token::Macdef => sc.lexer.skip_to_empty_line(),
                Token::Literal | Token::Junk => (),
            }
        }
        Ok(sc.found)
    }
}

/// A random netrc file: keywords, values, junk and parts of entries, in any
/// case, quoted or not, between blanks, line ends, empty lines and comments.
///
/// Without a `\r` but before a `\n`, which is read differently: here it is a
/// blank. For curl it ends an empty token if a blank follows it, and a `#`
/// after it doesn't start a comment.
fn random_netrc(rng: &mut fastrand::Rng) -> String {
    const WORDS: &[&str] = &[
        "machine",
        "MACHINE",
        "login",
        "password",
        "PASSWORD",
        "account",
        "macdef",
        "default",
        "h",
        "H",
        "g",
        "a",
        "p",
        "#c",
        "x#",
        "\"h\"",
        "\"a b\"",
        "\"\"",
        "\"",
        "\\",
        "\"machine\"",
        "\"\\n\\r\\t\\x\\\"\"",
        "a\"b\"",
        "\"a\"b",
        "\u{a0}",
        "\x0b",
        "é",
        "machine h",
        "machine h",
        "machine h login a password b",
        "login a",
        "password p",
    ];
    const GAPS: &[&str] = &[
        " ",
        " ",
        "\t",
        "\n",
        "\n",
        "\r\n",
        "\r\n\r\n",
        "\n\n",
        "\n \n",
        "\n# \"c\n",
        "\n\t#c\r\n",
        "",
        " \r\n",
    ];
    let mut netrc = String::new();
    for _ in 0..rng.usize(..14) {
        netrc.push_str(GAPS[rng.usize(..GAPS.len())]);
        netrc.push_str(WORDS[rng.usize(..WORDS.len())]);
    }
    netrc
}

#[test]
fn netrc_reads_like_curl() {
    let mut rng = fastrand::Rng::with_seed(1);
    let (mut found, mut rejected) = (0, 0);
    for _ in 0..100_000 {
        let netrc = random_netrc(&mut rng);
        let content = curl::file2memory(&netrc);
        let Ok(ours) = Netrc::parse(&netrc) else {
            // curl stops at the host it looks for, so one that isn't there
            // reads the whole file.
            assert_eq!(curl::scan(&content, "none"), Err(()), "{netrc:?}");
            rejected += 1;
            continue;
        };
        for host in ["h", "H", "g", "none"] {
            let ours = ours
                .login(host)
                .map(|login| (login.login.to_string(), login.password.to_string()));
            found += u32::from(ours.is_some());
            assert_eq!(Ok(ours), curl::scan(&content, host), "{netrc:?} {host}");
        }
    }
    assert!(
        found > 1000 && rejected > 100,
        "{found} found, {rejected} rejected"
    );
}
