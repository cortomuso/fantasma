use std::fmt::Write as _;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

/// Text made safe for HTML element content and quoted attribute values.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// A bare page: no scripts, no third-party anything, never cached, never framed,
/// and no `Referer` to other sites so tokens in its URL stay put. Not `no-referrer`:
/// under it browsers send `Origin: null` with the page's own form posts.
pub fn page(status: StatusCode, title: &str, body: &str) -> Response {
    render(
        status,
        title,
        body,
        "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
    )
}

/// A [`page`] that also runs [`PASSKEYS_SCRIPT`], our own and nothing else, which may call back
/// to this origin only. Without the script, or without `WebAuthn`, the page works as a bare one.
pub fn page_with_passkeys(status: StatusCode, title: &str, body: &str) -> Response {
    let body = format!("{body}\n<script src=\"{PASSKEYS_PATH}\" defer></script>");
    render(
        status,
        title,
        &body,
        "default-src 'none'; script-src 'self'; connect-src 'self'; form-action 'self'; \
         frame-ancestors 'none'",
    )
}

/// Answers a form by going on to `path`. Chrome applies `form-action` to every redirect after a
/// form, so one that ends at an app is blocked. `path` is ours, and redirects to the app from
/// there: Firefox for Android opens an `https` app link from a redirect but not from a refresh.
pub fn continue_to(path: &str) -> Response {
    let path = escape(path);
    page(
        StatusCode::OK,
        "Continue",
        &format!(
            "<meta http-equiv=\"refresh\" content=\"0;url={path}\">\n\
             <p>If nothing happens, <a href=\"{path}\">continue</a>.</p>"
        ),
    )
}

fn render(status: StatusCode, title: &str, body: &str, policy: &'static str) -> Response {
    let mut html = String::from(
        "<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
    );
    let _ = write!(html, "<title>{}</title>\n{body}\n", escape(title));
    (
        status,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("same-origin"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(policy),
            ),
        ],
        Html(html),
    )
        .into_response()
}

pub const PASSKEYS_PATH: &str = "/passkeys.js";
/// Drives the browser's `WebAuthn` API for the sign-in and account pages.
pub const PASSKEYS_SCRIPT: &str = include_str!("passkeys.js");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(
            escape(r#"<a href="x">Tom & Jerry's</a>"#),
            "&lt;a href=&quot;x&quot;&gt;Tom &amp; Jerry&#39;s&lt;/a&gt;"
        );
        assert_eq!(escape("plain"), "plain");
    }
}
