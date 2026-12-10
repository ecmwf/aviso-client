// (C) Copyright 2024- ECMWF and individual contributors.
//
// This software is licensed under the terms of the Apache Licence Version 2.0
// which can be obtained at http://www.apache.org/licenses/LICENSE-2.0.
// In applying this licence, ECMWF does not waive the privileges and immunities
// granted to it by virtue of its status as an intergovernmental organisation nor
// does it submit to any jurisdiction.

//! Resume key: a stable hash identifying a watch subscription.

use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Hash-input format version baked into every [`ResumeKey`]. Bump
/// when the hash inputs change in a way that would alter computed
/// digests for existing logical inputs; bumping invalidates any
/// keys stored under a previous version, surfacing as
/// [`StoreError::UnsupportedKeyFormatVersion`] on the next file
/// open.
///
/// [`StoreError::UnsupportedKeyFormatVersion`]: super::StoreError::UnsupportedKeyFormatVersion
pub(crate) const KEY_FORMAT_VERSION: u32 = 1;

/// A logical identifier for a watch subscription.
///
/// Same server + same event type + same filter = same key, regardless of
/// which `AvisoClient` instance computed it. The hash deliberately
/// excludes any server-side resume position (`from_id`, `from_date`):
/// those say where to resume, not which subscription this is.
///
/// The key is a SHA-256 digest plus the `key_format_version` of the
/// hash input. Two keys with the same digest but different format
/// versions are NOT equal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResumeKey {
    digest: [u8; 32],
    key_format_version: u32,
}

impl ResumeKey {
    /// Compute a resume key from its components.
    ///
    /// `base_url` is expected to be an HTTP(S) `aviso-server` URL.
    /// Other URL schemes are not rejected but are also not the
    /// intended workload; normalisation passes them through `url::Url`
    /// serialization plus the rules documented in the implementation
    /// (lowercased scheme and host, IPv6 host bracketing via
    /// `url::Host` Display, default-port stripping, userinfo
    /// removal, path preservation).
    ///
    /// The hash input uses length-prefix framing: each variable-length
    /// field is preceded by its byte length as a little-endian `u64`,
    /// and the optional schema fingerprint carries a one-byte tag
    /// (`0` absent, `1` present) before its length-and-bytes. Two
    /// distinct logical inputs cannot collide under this scheme,
    /// regardless of which bytes (including NUL) appear inside any
    /// field.
    ///
    /// Fallible because the filter is canonicalised via RFC 8785 JSON
    /// Canonicalization Scheme, which rejects inputs `serde_json::Value`
    /// would otherwise accept (such as floats outside finite range).
    ///
    /// # Errors
    ///
    /// Returns [`ResumeKeyError::CanonicaliseFilter`] if `filter` cannot
    /// be canonicalised.
    pub fn new(
        base_url: &Url,
        event_type: &str,
        filter: &serde_json::Value,
        schema_fingerprint: Option<&str>,
    ) -> Result<Self, ResumeKeyError> {
        let canonical_filter =
            serde_jcs::to_vec(filter).map_err(ResumeKeyError::CanonicaliseFilter)?;

        let mut hasher = Sha256::new();
        hasher.update(KEY_FORMAT_VERSION.to_le_bytes());
        write_field(&mut hasher, normalize_base_url(base_url).as_bytes());
        write_field(&mut hasher, event_type.as_bytes());
        write_field(&mut hasher, &canonical_filter);
        write_optional_field(&mut hasher, schema_fingerprint.map(str::as_bytes));

        Ok(Self {
            digest: hasher.finalize().into(),
            key_format_version: KEY_FORMAT_VERSION,
        })
    }

    /// Construct a `ResumeKey` from a raw digest and format version.
    /// Used by the file store when loading from disk.
    pub(crate) fn from_parts(digest: [u8; 32], key_format_version: u32) -> Self {
        Self {
            digest,
            key_format_version,
        }
    }

    /// The 32-byte SHA-256 digest.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.digest
    }

    /// The digest as a 64-character lowercase hex string.
    ///
    /// Note: `key_format_version` is part of [`PartialEq`] for `ResumeKey`
    /// AND contributes to the digest (it is fed into the hash before the
    /// other fields, so two `ResumeKey`s with the same logical inputs
    /// but different format versions produce different hex strings).
    /// What this hex does NOT do is encode the version as a separately
    /// recoverable component: you cannot read the version back out of
    /// the digest. The file format stores the version at the file level
    /// so it can be compared against the current `KEY_FORMAT_VERSION`
    /// on read.
    #[must_use]
    pub fn as_hex(&self) -> String {
        hex::encode(self.digest)
    }

    /// Hash-input format version baked into this key.
    #[must_use]
    pub fn key_format_version(&self) -> u32 {
        self.key_format_version
    }
}

/// Errors specific to resume-key construction.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ResumeKeyError {
    /// Filter could not be canonicalised under RFC 8785.
    #[error("filter canonicalisation failed: {0}")]
    CanonicaliseFilter(#[source] serde_json::Error),
}

/// Normalise a base URL for stable hashing.
///
/// Rules:
/// - Lowercase scheme.
/// - Render host via [`url::Host`] Display so IPv6 literals are
///   bracketed (e.g. `[::1]`), then lowercase. Bracketing prevents
///   `https://[::1]:8443/` from collapsing into a form ambiguous
///   with a (hypothetical) raw `host:port` literal.
/// - Strip default port (`:80` for http, `:443` for https).
/// - Strip userinfo (username/password embedded in URL).
/// - Strip query and fragment (base URLs should have neither).
/// - Preserve path; empty path becomes `/`.
fn normalize_base_url(url: &Url) -> String {
    let scheme = url.scheme().to_ascii_lowercase();
    let host = url
        .host()
        .map_or_else(String::new, |h| h.to_string().to_ascii_lowercase());
    let port_part = match (url.port(), scheme.as_str()) {
        (Some(80), "http") | (Some(443), "https") | (None, _) => String::new(),
        (Some(p), _) => format!(":{p}"),
    };
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    format!("{scheme}://{host}{port_part}{path}")
}

/// Hash one variable-length field with a `u64` little-endian length
/// prefix. Injective when called for a fixed schema of fields.
///
/// The `usize -> u64` cast is lossless on every Rust-supported target
/// (`usize` is at most 64 bits today). If Rust ever targets a wider
/// pointer size this becomes a narrowing cast and the injectivity
/// argument needs revisiting.
fn write_field(hasher: &mut Sha256, bytes: &[u8]) {
    let len = bytes.len() as u64;
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

/// Hash an optional field: one tag byte (`0` absent, `1` present),
/// then a length-prefix field when present.
fn write_optional_field(hasher: &mut Sha256, bytes: Option<&[u8]>) {
    match bytes {
        Some(b) => {
            hasher.update([1u8]);
            write_field(hasher, b);
        }
        None => {
            hasher.update([0u8]);
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: unwrap and panic on unexpected variant are the standard test diagnostics"
)]
mod tests {
    use serde_json::json;
    use url::Url;

    use super::{KEY_FORMAT_VERSION, ResumeKey, normalize_base_url};

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn deterministic_for_same_inputs() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn different_base_url_gives_different_key() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://b/"), "mars", &json!({}), None).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn different_event_type_gives_different_key() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "atms", &json!({}), None).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn different_filter_value_gives_different_key() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({"k": "1"}), None).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "mars", &json!({"k": "2"}), None).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn filter_key_reordering_does_not_affect_key() {
        let a = ResumeKey::new(
            &url("https://a/"),
            "mars",
            &json!({"a": "1", "b": "2"}),
            None,
        )
        .unwrap();
        let b = ResumeKey::new(
            &url("https://a/"),
            "mars",
            &json!({"b": "2", "a": "1"}),
            None,
        )
        .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn nested_filter_object_reordering_does_not_affect_key() {
        let a = ResumeKey::new(
            &url("https://a/"),
            "mars",
            &json!({"outer": {"x": "1", "y": "2"}}),
            None,
        )
        .unwrap();
        let b = ResumeKey::new(
            &url("https://a/"),
            "mars",
            &json!({"outer": {"y": "2", "x": "1"}}),
            None,
        )
        .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn schema_fingerprint_none_vs_some_empty_differ() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "mars", &json!({}), Some("")).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn schema_fingerprint_distinct_values_differ() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), Some("v1")).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "mars", &json!({}), Some("v2")).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn empty_filter_object_hashes_deterministically() {
        let a = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.as_hex().len(), 64);
    }

    #[test]
    fn as_hex_is_64_lowercase_chars() {
        let k = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        let hex = k.as_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    }

    #[test]
    fn key_format_version_is_current() {
        let k = ResumeKey::new(&url("https://a/"), "mars", &json!({}), None).unwrap();
        assert_eq!(k.key_format_version(), KEY_FORMAT_VERSION);
    }

    #[test]
    fn event_type_with_nul_byte_does_not_collide_with_different_inputs() {
        // Length-prefix framing makes raw NUL bytes inside any single
        // field harmless: framing boundaries are determined by the
        // length prefix, not by sentinel bytes inside the data. These
        // adversarial inputs would have collided under a NUL-separator
        // scheme; under length-prefix they cannot, and this test pins
        // that property against future framing changes.
        let with_nul = ResumeKey::new(&url("https://a/"), "a\x00b", &json!({}), None).unwrap();
        let separate = ResumeKey::new(&url("https://a/"), "a", &json!({"_": "b"}), None).unwrap();
        assert_ne!(with_nul, separate);
    }

    #[test]
    fn schema_fingerprint_with_nul_does_not_collide_with_longer_event_type() {
        let fp_nul =
            ResumeKey::new(&url("https://a/"), "mars", &json!({}), Some("v\x001")).unwrap();
        let no_fp = ResumeKey::new(&url("https://a/"), "marsfp:v\x001", &json!({}), None).unwrap();
        assert_ne!(fp_nul, no_fp);
    }

    #[test]
    fn from_parts_with_different_format_versions_are_not_equal() {
        let a = ResumeKey::from_parts([0u8; 32], 1);
        let b = ResumeKey::from_parts([0u8; 32], 2);
        assert_ne!(a, b, "same digest, different format version must differ");
    }

    #[test]
    fn normalize_lowercases_scheme_and_host() {
        assert_eq!(
            normalize_base_url(&url("HTTPS://Aviso.Example/")),
            "https://aviso.example/"
        );
    }

    #[test]
    fn normalize_strips_default_ports() {
        assert_eq!(
            normalize_base_url(&url("https://aviso.example:443/")),
            "https://aviso.example/"
        );
        assert_eq!(
            normalize_base_url(&url("http://aviso.example:80/")),
            "http://aviso.example/"
        );
    }

    #[test]
    fn normalize_preserves_non_default_port() {
        assert_eq!(
            normalize_base_url(&url("https://aviso.example:8443/")),
            "https://aviso.example:8443/"
        );
    }

    #[test]
    fn normalize_strips_userinfo() {
        assert_eq!(
            normalize_base_url(&url("https://user:pass@aviso.example/")),
            "https://aviso.example/"
        );
    }

    #[test]
    fn normalize_preserves_path() {
        assert_eq!(
            normalize_base_url(&url("https://aviso.example/path/")),
            "https://aviso.example/path/"
        );
    }

    #[test]
    fn normalize_brackets_ipv6_host() {
        // Regression fixture for the IPv6 collision bug:
        // before bracketing, `https://[::1]:8443/` normalised to
        // `https://::1:8443/`, ambiguous with a literal host:port
        // form. Bracketing makes the host boundary explicit.
        assert_eq!(
            normalize_base_url(&url("https://[::1]:8443/")),
            "https://[::1]:8443/"
        );
        assert_eq!(
            normalize_base_url(&url("https://[2001:db8::1]/")),
            "https://[2001:db8::1]/"
        );
    }

    #[test]
    fn ipv6_compressed_and_expanded_forms_produce_same_key() {
        // The url crate canonicalises IPv6 to compressed form before
        // we see the host. Two URLs that differ only in IPv6
        // formatting must therefore produce the same key.
        let compressed = ResumeKey::new(&url("https://[::1]/"), "mars", &json!({}), None).unwrap();
        let expanded =
            ResumeKey::new(&url("https://[0:0:0:0:0:0:0:1]/"), "mars", &json!({}), None).unwrap();
        assert_eq!(compressed, expanded);
    }

    #[test]
    fn distinct_ipv6_hosts_produce_distinct_keys() {
        let a = ResumeKey::new(&url("https://[::1]:8443/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(&url("https://[::2]:8443/"), "mars", &json!({}), None).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn normalize_equivalent_urls_produce_same_key() {
        let a = ResumeKey::new(&url("HTTPS://Aviso.Example/"), "mars", &json!({}), None).unwrap();
        let b = ResumeKey::new(
            &url("https://user:pass@aviso.example:443/"),
            "mars",
            &json!({}),
            None,
        )
        .unwrap();
        assert_eq!(a, b);
    }

    /// Resume keys are stored on disk, so the digest for a given input
    /// must never change, including across dependency updates. The
    /// expected values were computed once and must not be regenerated
    /// unless `KEY_FORMAT_VERSION` changes.
    #[test]
    fn digests_are_stable_across_releases() {
        let cases = [
            (
                ResumeKey::new(&url("https://aviso.example/"), "mars", &json!({}), None),
                "2797e87c3f69fc4b7763f13df18869dcc15465c651bb25968b36c28b4cdb3061",
            ),
            (
                ResumeKey::new(
                    &url("https://aviso.example:8443/api/"),
                    "dissemination",
                    &json!({
                        "destination": "FOO",
                        "class": "od",
                        "date": 20_261_209,
                        "step": [0, 6, 12],
                        "nested": {"z": true, "a": null},
                    }),
                    Some("schema-v1"),
                ),
                "4581723e7365e1f57fe816d5a14ba873110d202fa3ebe367590c35a2878f67b6",
            ),
            (
                ResumeKey::new(
                    &url("http://127.0.0.1:8000/"),
                    "polygon",
                    &json!({
                        "name": "caf\u{e9} \u{1F600} \"quoted\"\n",
                        "lat": -0.0,
                        "lon": 13.405,
                        "tiny": 1e-7,
                        "huge": 1e21,
                        "max_safe": 9_007_199_254_740_991_i64,
                        "pow2_60": 1_152_921_504_606_846_976_u64,
                    }),
                    None,
                ),
                "84e6da0d1eec8ae1f869c97382350523c50350d9ab6402506922d01a68a99704",
            ),
        ];
        for (i, (key, expected)) in cases.into_iter().enumerate() {
            assert_eq!(key.unwrap().as_hex(), expected, "case {i}");
        }
    }
}
