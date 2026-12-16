//! The request pipeline, outermost first:
//!
//! 0. [`path_canon`]: one spelling of the path (repeated slashes collapsed, dot segments
//!    refused) before any gate reads it, so every gate judges the path the router matches.
//!    Right after it, [`language`]: the language the request asks for (`X-Octo-Language`
//!    only), so every gate and handler reads the same one.
//! 1. [`client_address`]: who is asking, worked out once (the person behind the trusted
//!    proxies, else the peer) and put on the request for everything that makes a call for them.
//! 2. [`request_log`]: the hosting layer's "Request starting/finished" lines.
//! 3. [`forwarded`]: the forwarded scheme (only `X-Forwarded-Proto`).
//! 4. [`admin_port_split`]: the dashboard's own port, before anything else answers, so the
//!    wrong port never even serves a static file. The dashboard's page on the main port answers
//!    a small page that says the dashboard has its own port.
//! 5. [`admin_headers`]: the admin security headers, on every /admin and /api/admin answer,
//!    the guard's and the gate's refusals included.
//! 6. [`admin_guard`]: the admin request guard, outside CORS so it strips CORS headers.
//! 7. [`admin_sign_in_gate`]: the sign-in gate, nothing under /api/admin answers a caller who
//!    is not signed in.
//! 8. [`cors`]: CORS with the default policy.
//! 9. [`exception`]: the panic handler, inside CORS so error responses keep the CORS headers.
//! 10. [`size_flag`]: a size on every song in the answers to the apps that hide songs without
//!     one, read from the finished answer so the family rules and every handler came first.
//! 11. Path canonicalization.
//! 12. [`family_gate`]: with Family on, who is asking, members signed in to Navidrome with
//!     their hidden passwords, and the family rules. With Family off it hands every request
//!     on untouched, except under Outside music Off, when a `/rest` call meets only
//!     [`outside_off`]: its refusal of outside ids and its answer rule.
//! 13. [`serve_context`]: who is asking and Octo's held files, read once for every row an
//!     answer lists (what each outside song's next play serves this caller).
//! 14. [`heart_marks`]: the outside songs a caller hearted read as their favorites, waiting
//!     downloads and library copies a heart made the favorite.
//! 15. [`bpm_fill`]: a library song's measured tempo on its rows that have none, and no
//!     validators either way while any tempo is known; innermost, so it reads the caller's shape
//!     from the serve context and each answer as its handler wrote it.
//! 16. The routes (static files are routes too), falling back to the catch-all.
//!
//! There is no raw-body layer: an axum handler that needs the raw body extracts it as `Bytes`
//! and parses the form or JSON from those bytes itself, so the bytes are still there for the
//! faithful relay.

pub mod admin_guard;
pub mod admin_headers;
pub mod admin_port_split;
pub mod admin_sign_in_gate;
pub mod bpm_fill;
pub mod client_address;
#[cfg(test)]
mod client_address_tests;
pub mod cors;
pub mod exception;
#[cfg(test)]
mod family_bypass_tests;
pub mod family_gate;
#[cfg(test)]
mod family_reading_tests;
pub mod forwarded;
pub mod heart_marks;
pub mod language;
pub mod outside_off;
pub mod path_canon;
pub mod request_log;
pub mod serve_context;
pub mod size_flag;

/// Whether `path`'s non-empty `/`-separated segments start with `prefix`, ignoring ASCII case.
pub(crate) fn has_segment_prefix(path: &str, prefix: &[&str]) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    prefix.iter().all(|expected| {
        segments
            .next()
            .is_some_and(|segment| segment.eq_ignore_ascii_case(expected))
    })
}

/// Whether `path`'s non-empty `/`-separated segments start with `prefix`'s non-empty segments,
/// ignoring ASCII case.
pub(crate) fn has_path_prefix(path: &str, prefix: &str) -> bool {
    let mut path_segments = path.split('/').filter(|segment| !segment.is_empty());
    let mut prefix_segments = prefix.split('/').filter(|segment| !segment.is_empty());
    let Some(first) = prefix_segments.next() else {
        return false;
    };
    std::iter::once(first).chain(prefix_segments).all(|expected| {
        path_segments
            .next()
            .is_some_and(|segment| segment.eq_ignore_ascii_case(expected))
    })
}
