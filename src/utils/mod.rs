//! Utility functions

mod fetch;
mod hash;

pub use fetch::{
    fetch_content, is_public_ip, validate_url, UrlNotAllowed, ALLOW_PRIVATE_URLS_ENV,
    MAX_FETCH_BYTES, MAX_REDIRECTS,
};
pub use hash::generate_hash;
