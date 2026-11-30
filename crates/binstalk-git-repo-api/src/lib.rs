pub mod gh_api_client;
pub mod git_refs;
pub mod release_assets;

use compact_str::CompactString;

/// `input` percent-decoded, or `None` if it isn't UTF-8 then.
pub(crate) fn percent_decode(input: &str) -> Option<CompactString> {
    percent_encoding::percent_decode_str(input)
        .decode_utf8()
        .ok()
        .map(Into::into)
}

#[cfg(test)]
mod test {
    use binstalk_downloader::remote;

    /// A client sending github.com and gitlab.com to a local mirror that
    /// 404s everything, as one that doesn't serve their pages.
    pub(crate) fn client_with_404_mirror() -> remote::Client {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            num::{NonZeroU16, NonZeroU64},
            thread,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Detached: it answers until the test ends.
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 1024]);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let builder = remote::Client::default_builder(
            "test",
            None,
            true,
            Default::default(),
            &mut std::iter::empty(),
        )
        .mirrors(
            ["https://github.com/", "https://gitlab.com/"]
                .map(|from| format!("{from}=http://{addr}/m/").parse().unwrap()),
        );
        remote::Client::from_builder(
            builder,
            NonZeroU16::new(10).unwrap(),
            NonZeroU64::new(100).unwrap(),
        )
        .unwrap()
    }
}
