use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

/// SHA-256 digest of an accepted token. Only hashes are held in memory and
/// in configuration; plaintext tokens exist solely in the publisher's CI
/// secrets.
pub type TokenHash = [u8; 32];

pub fn hash_token(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

/// Parses one configured token hash (64 hex chars, optionally prefixed with
/// `sha256:`).
pub fn parse_token_hash(s: &str) -> Result<TokenHash> {
    let hex_str = s.trim().strip_prefix("sha256:").unwrap_or(s.trim());
    let bytes = hex::decode(hex_str)
        .with_context(|| format!("token hash `{hex_str}` is not valid hex"))?;
    let Ok(hash) = bytes.try_into() else {
        bail!("token hash must be a 64-character hex SHA-256 digest");
    };
    Ok(hash)
}

pub fn token_matches(provided: &str, accepted: &[TokenHash]) -> bool {
    // Comparing digests rather than plaintext keeps the comparison time from
    // leaking token prefixes.
    let provided = hash_token(provided);
    accepted.iter().any(|h| *h == provided)
}

/// Generates a fresh token and its hash: the token goes into the publisher's
/// CI secrets, the hash into the server's configuration.
pub fn generate_token() -> Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).context("gathering randomness")?;
    let token = format!("wasix_{}", hex::encode(bytes));
    let hash = hex::encode(hash_token(&token));
    Ok((token, hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_round_trips() {
        let (token, hash) = generate_token().unwrap();
        assert!(token.starts_with("wasix_") && token.len() == 6 + 64);
        let parsed = parse_token_hash(&hash).unwrap();
        assert!(token_matches(&token, &[parsed]));
        assert!(!token_matches("wasix_someothertoken", &[parsed]));
        // Two calls never collide.
        assert_ne!(generate_token().unwrap().0, token);
    }

    #[test]
    fn matches_any_of_multiple_hashes() {
        let old = hash_token("old-token");
        let new = hash_token("new-token");
        // Both tokens work while rotating.
        assert!(token_matches("old-token", &[old, new]));
        assert!(token_matches("new-token", &[old, new]));
        assert!(!token_matches("other", &[old, new]));
        // No configured hashes matches nothing.
        assert!(!token_matches("old-token", &[]));
    }

    #[test]
    fn parses_hashes_with_and_without_prefix() {
        let hex64 = "a".repeat(64);
        assert!(parse_token_hash(&hex64).is_ok());
        assert!(parse_token_hash(&format!("sha256:{hex64}")).is_ok());
        assert!(parse_token_hash(&format!(" {hex64} ")).is_ok());
        assert!(parse_token_hash("deadbeef").is_err());
        assert!(parse_token_hash("not-hex-at-all").is_err());
        // A plaintext-looking token is rejected, catching misconfiguration.
        assert!(parse_token_hash("wasix_abc123").is_err());
    }
}
