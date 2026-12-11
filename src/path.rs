//! URL path segments built from caller values; every client builds its paths through these.
use crate::error::{ClientError, ClientResult};

/// Trimmed value for a path segment; rejects blank and the dot segments `.` and `..`.
pub(crate) fn checked<'a>(arg: &str, value: &'a str) -> ClientResult<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ClientError::invalid(format!("{arg} must not be empty")));
    }
    if is_dot_segment(trimmed) {
        return Err(ClientError::invalid(format!(
            "{arg} must not be \".\" or \"..\""
        )));
    }
    Ok(trimmed)
}

/// Percent-encodes every byte but ASCII letters, digits, `-` and `_`. For query values; path segments use `segment`.
pub(crate) fn encode(value: &str) -> String {
    encode_with(value, false)
}

/// One path segment: `checked`, then `encode`.
pub(crate) fn segment(arg: &str, value: &str) -> ClientResult<String> {
    Ok(encode(checked(arg, value)?))
}

/// One path segment that keeps `.` literal (Bitbucket slugs, refs, file names): `checked`, then encode all but letters, digits, `-`, `_`, `.`.
pub(crate) fn segment_keep_dot(arg: &str, value: &str) -> ClientResult<String> {
    Ok(encode_with(checked(arg, value)?, true))
}

/// One numeric id segment: trimmed, not blank, ASCII digits only.
pub(crate) fn numeric_segment(arg: &str, value: &str) -> ClientResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ClientError::invalid(format!("{arg} must not be empty")));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ClientError::invalid(format!(
            "{arg} must be a numeric id, got {value:?}"
        )));
    }
    Ok(trimmed.to_string())
}

/// A repository file path, encoded per segment with `/` kept (dots stay literal, dot segments are rejected).
pub(crate) fn file_path(value: &str) -> ClientResult<String> {
    let trimmed = value.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(ClientError::invalid("path must not be empty"));
    }
    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            return Err(ClientError::invalid("path must not contain empty segments"));
        }
        if is_dot_segment(segment) {
            return Err(ClientError::invalid(
                "path segment must not be \".\" or \"..\"",
            ));
        }
        segments.push(encode_with(segment, true));
    }
    Ok(segments.join("/"))
}

fn is_dot_segment(s: &str) -> bool {
    s == "." || s == ".."
}

fn encode_with(value: &str, keep_dot: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(b as char),
            b'.' if keep_dot => out.push('.'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOT_MESSAGE_SUFFIX: &str = "must not be \".\" or \"..\"";

    fn invalid(msg: &str) -> ClientError {
        ClientError::invalid(msg)
    }

    #[test]
    fn checked_trims_and_rejects_blank_and_dot_segments() {
        assert_eq!(checked("issue_key", " PROJ-1 "), Ok("PROJ-1"));
        assert_eq!(checked("k", "  "), Err(invalid("k must not be empty")));
        assert_eq!(
            checked("k", " .. "),
            Err(invalid(&format!("k {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(
            checked("k", "."),
            Err(invalid(&format!("k {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(checked("k", "..."), Ok("..."));
        assert_eq!(checked("k", "a/../b"), Ok("a/../b"));
    }

    #[test]
    fn segment_encodes_one_segment() {
        assert_eq!(encode("PROJ-1"), "PROJ-1");
        assert_eq!(encode("AZaz09-_"), "AZaz09-_");
        assert_eq!(encode("a/b"), "a%2Fb");
        assert_eq!(encode("x y"), "x%20y");
        assert_eq!(encode(".."), "%2E%2E");
        assert_eq!(encode("é"), "%C3%A9");
        assert_eq!(encode(""), "");
        assert_eq!(
            segment("issue_key", " PROJ-1/x ").as_deref(),
            Ok("PROJ-1%2Fx")
        );
        assert_eq!(
            segment("issue_key", "a/../b").as_deref(),
            Ok("a%2F%2E%2E%2Fb")
        );
        assert_eq!(
            segment("issue_key", ".."),
            Err(invalid(&format!("issue_key {DOT_MESSAGE_SUFFIX}")))
        );
    }

    #[test]
    fn segment_keep_dot_keeps_dots_but_rejects_dot_segments() {
        assert_eq!(
            segment_keep_dot("repo_slug", "my.repo").as_deref(),
            Ok("my.repo")
        );
        assert_eq!(
            segment_keep_dot("repo_slug", "a/../b").as_deref(),
            Ok("a%2F..%2Fb")
        );
        assert_eq!(
            segment_keep_dot("repo_slug", "."),
            Err(invalid(&format!("repo_slug {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(
            segment_keep_dot("repo_slug", " .. "),
            Err(invalid(&format!("repo_slug {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(
            segment_keep_dot("repo_slug", "  "),
            Err(invalid("repo_slug must not be empty"))
        );
    }

    #[test]
    fn numeric_segment_trims_and_rejects_non_digits() {
        assert_eq!(
            numeric_segment("link_id", " 20001 ").as_deref(),
            Ok("20001")
        );
        assert_eq!(
            numeric_segment("comment_id", "10042?x=1"),
            Err(invalid(
                "comment_id must be a numeric id, got \"10042?x=1\""
            ))
        );
        assert_eq!(
            numeric_segment("comment_id", "."),
            Err(invalid("comment_id must be a numeric id, got \".\""))
        );
        assert_eq!(
            numeric_segment("attachment_id", ".."),
            Err(invalid("attachment_id must be a numeric id, got \"..\""))
        );
        assert_eq!(
            numeric_segment("comment_id", ""),
            Err(invalid("comment_id must not be empty"))
        );
        assert_eq!(
            numeric_segment("page_id", "\u{0661}\u{0662}"),
            Err(invalid(
                "page_id must be a numeric id, got \"\u{0661}\u{0662}\""
            ))
        );
    }

    #[test]
    fn file_path_encodes_per_segment_and_rejects_dot_segments() {
        assert_eq!(file_path(" /src/a b.rs/ ").as_deref(), Ok("src/a%20b.rs"));
        assert_eq!(file_path("app/Info.plist").as_deref(), Ok("app/Info.plist"));
        assert_eq!(
            file_path("/docs/my file#1.md").as_deref(),
            Ok("docs/my%20file%231.md")
        );
        assert_eq!(
            file_path("a/../b"),
            Err(invalid(&format!("path segment {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(
            file_path("./a"),
            Err(invalid(&format!("path segment {DOT_MESSAGE_SUFFIX}")))
        );
        assert_eq!(
            file_path("a//b"),
            Err(invalid("path must not contain empty segments"))
        );
        assert_eq!(file_path("  "), Err(invalid("path must not be empty")));
        assert_eq!(file_path("/"), Err(invalid("path must not be empty")));
    }

    #[test]
    fn segment_handles_a_thousand_times_the_examples() {
        let long = "a/".repeat(1000);
        let expected = "a%2F".repeat(1000);
        assert_eq!(
            segment("issue_key", &long).as_deref(),
            Ok(expected.as_str())
        );
    }
}
