pub mod gh_api_client;
pub mod gh_token;
pub mod git_credentials;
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
