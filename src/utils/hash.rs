//! Hash generation utilities

use sha2::{Digest, Sha256};

use crate::models::Config;

/// Generate a hash for caching purposes
///
/// Creates a SHA-256 hash based on the URL and configuration parameters.
///
/// # Arguments
///
/// * `url` - The URL being processed
/// * `config` - The configuration used for processing
///
/// # Returns
///
/// A hexadecimal string representation of the hash
pub fn generate_hash(url: &str, config: &Config) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url);
    hasher.update(&config.chunking_type);
    hasher.update(config.chunking_size.to_string());
    hasher.update(&config.embedding_model);
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            use std::fmt::Write;
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_lowercase_hex() {
        let config = Config {
            chunking_type: "words".to_string(),
            chunking_size: 100,
            embedding_model: "m".to_string(),
        };
        assert_eq!(
            generate_hash("https://example.com", &config),
            "a5dbd8c61d66bce5e5699db605d24b8fec5b5c51725362e9a95f022fb5e60ca8"
        );
    }
}
