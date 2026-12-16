//! The request's language (PLAN §4.14b B1, B2): read once, right after the path is canonical,
//! from `X-Octo-Language` alone (no `Accept-Language`), matched on its primary subtag ignoring
//! case, English when the header is missing or names a language Octo does not speak. Handlers
//! take [`RequestLanguage`]. Only code that renders words marks its answer, with
//! [`with_content_language`] or [`set_content_language`], which also add `Vary: X-Octo-Language`;
//! there is no blanket layer, so a relayed or wordless answer never claims a language.

use std::convert::Infallible;

use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use octo_core::i18n::Lang;

/// The header every Octo app and web page sends with its current language.
pub const LANGUAGE_HEADER: &str = "x-octo-language";

/// The language a request asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestLanguage {
    /// English unless the header named a language Octo speaks.
    pub lang: Lang,
    /// Whether the header named a language Octo speaks; only then is it worth remembering.
    pub explicit: bool,
}

impl RequestLanguage {
    /// What `headers` ask for: the first `X-Octo-Language` value naming a language Octo speaks.
    pub fn from_headers(headers: &HeaderMap) -> RequestLanguage {
        headers
            .get_all(LANGUAGE_HEADER)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(Lang::parse)
            .map(|lang| RequestLanguage { lang, explicit: true })
            .unwrap_or_default()
    }

    /// The language the layer put on a request; English, not explicit, when it is not there.
    pub fn of(extensions: &Extensions) -> RequestLanguage {
        extensions.get::<RequestLanguage>().copied().unwrap_or_default()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequestLanguage {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Infallible> {
        Ok(RequestLanguage::of(&parts.extensions))
    }
}

/// The layer: puts the request's [`RequestLanguage`] on it.
pub async fn language(mut req: Request, next: Next) -> Response {
    let asked = RequestLanguage::from_headers(req.headers());
    req.extensions_mut().insert(asked);
    next.run(req).await
}

/// Marks answer headers whose words are in `lang`: `Content-Language`, and `X-Octo-Language`
/// added to `Vary` unless `Vary` already names it or is `*`.
pub fn set_content_language(headers: &mut HeaderMap, lang: Lang) {
    headers.insert(header::CONTENT_LANGUAGE, HeaderValue::from_static(lang.code()));
    let varies = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|name| name == "*" || name.eq_ignore_ascii_case(LANGUAGE_HEADER));
    if !varies {
        headers.append(header::VARY, HeaderValue::from_static("X-Octo-Language"));
    }
}

/// [`set_content_language`] on a whole answer.
pub fn with_content_language(mut res: Response, lang: Lang) -> Response {
    set_content_language(res.headers_mut(), lang);
    res
}

#[cfg(test)]
#[path = "language_tests.rs"]
pub(crate) mod tests;
