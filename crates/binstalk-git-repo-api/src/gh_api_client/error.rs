use std::{error, fmt, time::Duration};

use binstalk_types::errors::{Exn, FrameExt};
use compact_str::CompactString;
use serde::{Deserialize, de::Deserializer};
use thiserror::Error as ThisError;

/// The kinds of [`GhApiClient`](super::GhApiClient) errors that callers can
/// recover from.
///
/// Find them anywhere in an error tree with [`GhApiErrorExt`].
#[derive(ThisError, Debug)]
#[non_exhaustive]
pub enum GhApiError {
    #[error("GitHub API rate limit reached{}. Without a GitHub token it is 60 requests per hour", resets_in(*retry_after))]
    RateLimit { retry_after: Option<Duration> },

    #[error("Corresponding resource is not found")]
    NotFound,

    #[error("Does not have permission to access the API")]
    Unauthorized,
}

/// When the rate limit resets, rounded up to minutes.
fn resets_in(retry_after: Option<Duration>) -> String {
    retry_after.map_or_else(String::new, |retry_after| {
        format!(
            ", it resets in {} min",
            retry_after.as_millis().div_ceil(60_000)
        )
    })
}

/// Classify an error tree returned by [`GhApiClient`](super::GhApiClient).
pub trait GhApiErrorExt {
    /// The first [`GhApiError`] in the tree, if any.
    fn gh_api_error(&self) -> Option<&GhApiError>;

    /// Returns `Some(retry_after)` if this is [`GhApiError::RateLimit`].
    fn rate_limit(&self) -> Option<Option<Duration>> {
        match self.gh_api_error()? {
            GhApiError::RateLimit { retry_after } => Some(*retry_after),
            _ => None,
        }
    }

    /// Returns true if this is [`GhApiError::NotFound`].
    fn is_not_found(&self) -> bool {
        matches!(self.gh_api_error(), Some(GhApiError::NotFound))
    }

    /// Returns true if this is [`GhApiError::Unauthorized`].
    fn is_unauthorized(&self) -> bool {
        matches!(self.gh_api_error(), Some(GhApiError::Unauthorized))
    }
}

impl GhApiErrorExt for Exn {
    fn gh_api_error(&self) -> Option<&GhApiError> {
        self.find()
    }
}

impl GhGraphQLErrors {
    /// Classify the errors, keeping `self` as the cause unless it is a
    /// rate-limit or not-found error.
    ///
    /// * `retry_after` - When the rate limit resets, if the headers of the
    ///   response say.
    #[track_caller]
    pub(super) fn classify(self, retry_after: Option<Duration>) -> Exn {
        if self.is_rate_limited() {
            Exn::from(GhApiError::RateLimit { retry_after })
        } else if self.is_not_found_error() {
            Exn::from(GhApiError::NotFound)
        } else {
            Exn::from(self)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct GhGraphQLErrors(Box<[GraphQLError]>);

impl GhGraphQLErrors {
    fn is_rate_limited(&self) -> bool {
        self.0
            .iter()
            .any(|error| matches!(error.error_type, GraphQLErrorType::RateLimited))
    }

    fn is_not_found_error(&self) -> bool {
        self.0
            .iter()
            .any(|error| matches!(&error.error_type, GraphQLErrorType::Other(error_type) if *error_type == "NOT_FOUND"))
    }
}

impl error::Error for GhGraphQLErrors {}

impl fmt::Display for GhGraphQLErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let last_error_index = self.0.len() - 1;

        for (i, error) in self.0.iter().enumerate() {
            write!(
                f,
                "type: '{error_type}', msg: '{msg}'",
                error_type = error.error_type,
                msg = error.message,
            )?;

            for location in error.locations.as_deref().into_iter().flatten() {
                write!(
                    f,
                    ", occurred on query line {line} col {col}",
                    line = location.line,
                    col = location.column
                )?;
            }

            for (k, v) in &error.others {
                write!(f, ", {k}: {v}")?;
            }

            if i < last_error_index {
                f.write_str("\n")?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct GraphQLError {
    message: CompactString,
    locations: Option<Box<[GraphQLLocation]>>,

    #[serde(rename = "type")]
    error_type: GraphQLErrorType,

    #[serde(flatten, with = "tuple_vec_map")]
    others: Vec<(CompactString, serde_json::Value)>,
}

#[derive(Debug)]
pub(super) enum GraphQLErrorType {
    RateLimited,
    Other(CompactString),
}

impl fmt::Display for GraphQLErrorType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GraphQLErrorType::RateLimited => "RATE_LIMITED",
            GraphQLErrorType::Other(s) => s,
        })
    }
}

impl<'de> Deserialize<'de> for GraphQLErrorType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = CompactString::deserialize(deserializer)?;
        Ok(match &*s {
            // `RATE_LIMIT` is what GitHub sends as of 2026, clients knew it as `RATE_LIMITED`.
            "RATE_LIMIT" | "RATE_LIMITED" => GraphQLErrorType::RateLimited,
            _ => GraphQLErrorType::Other(s),
        })
    }
}

#[derive(Debug, Deserialize)]
struct GraphQLLocation {
    line: u64,
    column: u64,
}

#[cfg(test)]
mod test {
    use super::*;
    use serde::de::value::{BorrowedStrDeserializer, Error};

    macro_rules! assert_matches {
        ($expression:expr, $pattern:pat $(if $guard:expr)? $(,)?) => {
            match $expression {
                $pattern $(if $guard)? => true,
                expr => {
                    panic!(
                        "assertion failed: `{expr:?}` does not match `{}`",
                        stringify!($pattern $(if $guard)?)
                    )
                }
            }
        }
    }

    #[test]
    fn test_rate_limit_message() {
        let message = |retry_after| GhApiError::RateLimit { retry_after }.to_string();
        assert_eq!(
            message(Some(Duration::from_millis(2_999_572))),
            "GitHub API rate limit reached, it resets in 50 min. Without a GitHub token it is 60 requests per hour"
        );
        assert_eq!(
            message(None),
            "GitHub API rate limit reached. Without a GitHub token it is 60 requests per hour"
        );
    }

    #[test]
    fn test_graph_ql_error_type() {
        let deserialize = |input: &str| {
            GraphQLErrorType::deserialize(BorrowedStrDeserializer::<'_, Error>::new(input)).unwrap()
        };

        assert_matches!(deserialize("RATE_LIMITED"), GraphQLErrorType::RateLimited);
        assert_matches!(
            deserialize("rATE_LIMITED"),
            GraphQLErrorType::Other(val) if val == CompactString::const_new("rATE_LIMITED")
        );
    }
}
