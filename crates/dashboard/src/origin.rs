//! Refusing requests another site made a browser send.
//!
//! Implements `spec/15-dashboard.md` §2.4.
//!
//! The dashboard has no login of its own: whoever can reach it may pause the
//! alarms or replace the contact list. A page on any site can make an
//! operator's browser post here, so "can reach it" has to exclude that page.
//! The browser says which site asked, in headers the page cannot set.
//!
//! BusWatch has the same rule in its own `origin` module
//! (`spec/14-buswatch.md` §3.7). The two are separate because no crate they
//! share is about HTTP.

use axum::extract::Request;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::Response;

/// Whether a request with these headers may change something (§2.4.1).
///
/// # Examples
///
/// ```
/// use axum::http::{HeaderMap, Method};
/// use dashboard::origin::is_allowed;
///
/// let mut headers = HeaderMap::new();
/// headers.insert("host", "localhost:8000".parse().unwrap());
/// assert!(is_allowed(&Method::POST, &headers), "curl sends neither header");
///
/// headers.insert("origin", "http://localhost:8000".parse().unwrap());
/// assert!(is_allowed(&Method::POST, &headers));
///
/// headers.insert("origin", "https://other.example".parse().unwrap());
/// assert!(!is_allowed(&Method::POST, &headers));
/// assert!(is_allowed(&Method::GET, &headers), "a link is only a link");
/// ```
#[must_use]
pub fn is_allowed(method: &Method, headers: &HeaderMap) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if let Some(site) = headers.get("sec-fetch-site") {
        return site == "same-origin" || site == "none";
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };

    // Compared as authorities, so that case does not matter. Anything that
    // does not parse, `null` included, matches nothing.
    let origin = origin
        .to_str()
        .ok()
        .and_then(|origin| origin.split_once("://"))
        .and_then(|(_, authority)| authority.parse::<Authority>().ok());
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok());
    origin.is_some() && origin == host
}

/// The middleware: `refuse` answers instead of the route when
/// [`is_allowed`] says no.
pub async fn guard(request: Request, next: Next, refuse: fn() -> Response) -> Response {
    if is_allowed(request.method(), request.headers()) {
        next.run(request).await
    } else {
        // The site's name is not logged: it is whatever the sender wrote.
        tracing::warn!("refused a request that another site made a browser send");
        refuse()
    }
}
