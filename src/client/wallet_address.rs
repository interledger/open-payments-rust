use crate::request::UnauthenticatedRequest;
use crate::types::{JsonWebKeySet, WalletAddress};
use crate::Result;
use reqwest::{Client, Method};

pub(crate) async fn get_wallet_address(
    client: &Client,
    wallet_address_url: &str,
) -> Result<WalletAddress> {
    UnauthenticatedRequest::new(client, Method::GET, wallet_address_url.into())
        .build_and_execute()
        .await
}

pub(crate) async fn get_keys(client: &Client, wallet: &WalletAddress) -> Result<JsonWebKeySet> {
    let url = format!("{}/jwks.json", wallet.id.trim_end_matches('/'));

    let document: serde_json::Value = UnauthenticatedRequest::new(client, Method::GET, url)
        .build_and_execute()
        .await?;

    let keys = document
        .get("keys")
        .and_then(|keys| keys.as_array())
        .ok_or_else(|| {
            crate::OpClientError::other("JWKS response is missing a keys array".to_string())
        })?
        .iter()
        .filter(|key| supported_key(key))
        .cloned()
        .map(serde_json::from_value)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| crate::OpClientError::other(error.to_string()))?;

    Ok(JsonWebKeySet { keys })
}

fn supported_key(key: &serde_json::Value) -> bool {
    let matches =
        |field: &str, expected: &str| match key.get(field).and_then(|value| value.as_str()) {
            Some(value) => value == expected,
            None => true,
        };
    matches("alg", "EdDSA") && matches("kty", "OKP") && matches("crv", "Ed25519")
}

#[cfg(test)]
mod tests {
    use super::supported_key;
    use serde_json::json;

    #[test]
    fn skips_unsupported_key_types_and_keeps_ed25519_keys() {
        assert!(supported_key(&json!({
            "kid": "key-1",
            "alg": "EdDSA",
            "kty": "OKP",
            "crv": "Ed25519",
            "x": "abc"
        })));
        assert!(!supported_key(&json!({
            "kid": "rsa-key",
            "alg": "RS256",
            "kty": "RSA",
            "n": "abc",
            "e": "AQAB"
        })));
        assert!(supported_key(&json!({
            "kid": "broken",
            "alg": "EdDSA",
            "kty": "OKP",
            "crv": "Ed25519"
        })));
    }
}
