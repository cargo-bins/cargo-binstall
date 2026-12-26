use std::mem;

use base64::{Engine, prelude::BASE64_STANDARD};
use zeroize::Zeroizing;

use super::{
    Bytes, Url,
    header::{HeaderValue, InvalidHeaderValue},
};
use crate::{
    SecretString,
    errors::{Result, ResultExt},
    redact_url,
};

/// Parse `url`, with `url` in the error message on failure, without any credentials, query
/// or fragment, see [`redact_url`].
#[track_caller]
pub fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).or_raise_msg(format_args!("Failed to parse url `{}`", redact_url(url)))
}

/// A header value for a secret, such as a token.
///
/// It isn't copied: its clones share the buffer of `value`, which is zeroed once the last
/// one is dropped. It is also left out of `Debug` output.
pub fn sensitive_header_value(mut value: SecretString) -> Result<HeaderValue, InvalidHeaderValue> {
    sensitive_header(Zeroizing::new(mem::take(&mut **value).into_bytes()))
}

fn sensitive_header(value: Zeroizing<Vec<u8>>) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut value = HeaderValue::from_maybe_shared(Bytes::from_owner(value))?;
    value.set_sensitive(true);
    Ok(value)
}

/// The `Authorization` header of HTTP Basic authentication, a
/// [`sensitive_header_value`] too.
pub fn basic_auth(user: &[u8], password: Option<&[u8]>) -> HeaderValue {
    let mut credentials = Zeroizing::new(Vec::with_capacity(
        user.len() + 1 + password.map_or(0, <[u8]>::len),
    ));
    credentials.extend_from_slice(user);
    credentials.push(b':');
    credentials.extend_from_slice(password.unwrap_or_default());

    // Encoded in place: growing would leave a copy behind.
    const BASIC: &[u8] = b"Basic ";
    let len = base64::encoded_len(credentials.len(), true).expect("not too long");
    let mut header = Zeroizing::new(vec![0; BASIC.len() + len]);
    let (basic, encoded) = header.split_at_mut(BASIC.len());
    basic.copy_from_slice(BASIC);
    BASE64_STANDARD
        .encode_slice(&*credentials, encoded)
        .expect("sized for it");
    sensitive_header(header).expect("base64 is a valid header value")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_header_value_is_moved() {
        let token = SecretString::from_string("secret-token".into());
        let ptr = token.as_ptr();
        let value = sensitive_header_value(token).unwrap();
        assert!(value.is_sensitive());
        assert_eq!(value.as_bytes().as_ptr(), ptr);
    }
}
