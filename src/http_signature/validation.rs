use crate::http_signature::error::{HttpSignatureError, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use http::{HeaderMap, Request};

pub struct ValidationOptions<'a> {
    pub request: &'a Request<Option<String>>,
    pub headers: &'a HeaderMap,
    pub public_key: &'a VerifyingKey,
}

impl ValidationOptions<'_> {
    pub fn new<'a>(
        request: &'a Request<Option<String>>,
        headers: &'a HeaderMap,
        public_key: &'a VerifyingKey,
    ) -> ValidationOptions<'a> {
        ValidationOptions {
            request,
            headers,
            public_key,
        }
    }
}

fn signature_base_from_params(
    request: &Request<Option<String>>,
    components: &[&str],
    signature_params: &str,
) -> String {
    let mut parts = Vec::new();
    for component in components {
        let value = match *component {
            "@method" => request.method().as_str().to_string(),
            "@target-uri" => request.uri().to_string(),
            name => request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string(),
        };
        parts.push(format!("\"{component}\": {value}"));
    }
    parts.push(format!("\"@signature-params\": {signature_params}"));
    parts.join("\n")
}

fn signature_input_value(signature_input: &str) -> &str {
    match signature_input.split_once('=') {
        Some((label, value)) if !label.is_empty() && !label.contains('(') => value,
        _ => signature_input,
    }
}

fn parse_signature_input(signature_input: &str) -> Result<(Vec<String>, String, String)> {
    let mut components = Vec::new();
    let mut created = None;
    let mut keyid = None;
    let mut alg = None;

    let signature_input = signature_input_value(signature_input);
    let serialized = signature_input.to_string();

    for part in signature_input.split(';') {
        if let Some(inner) = part.strip_prefix('(').and_then(|p| p.strip_suffix(')')) {
            components = inner
                .split(' ')
                .map(|component| component.trim().trim_matches('"').to_string())
                .filter(|component| !component.is_empty())
                .collect();
        } else if let Some(value) = part.strip_prefix("created=") {
            created = value.parse::<i64>().ok();
        } else if let Some(value) = part.strip_prefix("keyid=") {
            keyid = Some(value.trim_matches('"').to_string());
        } else if let Some(value) = part.strip_prefix("alg=") {
            alg = Some(value.trim_matches('"').to_string());
        }
    }

    if created.is_none() {
        return Err(HttpSignatureError::Validation(
            "Missing created field".to_string(),
        ));
    }
    let keyid =
        keyid.ok_or_else(|| HttpSignatureError::Validation("Missing keyid field".to_string()))?;
    if alg.as_deref().is_some_and(|alg| alg != "ed25519") {
        return Err(HttpSignatureError::Validation(
            "Signature algorithm does not match the key".to_string(),
        ));
    }

    Ok((components, serialized, keyid))
}

fn signature_bytes(signature: &str) -> &str {
    let signature = signature.trim();
    if let Some((_, value)) = signature.split_once('=') {
        value.trim().trim_start_matches(':').trim_end_matches(':')
    } else {
        signature
    }
}

pub fn validate_signature(options: ValidationOptions<'_>) -> Result<()> {
    let signature_input = options
        .headers
        .get("Signature-Input")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            HttpSignatureError::Validation("Missing Signature-Input header".to_string())
        })?;

    let (components, signature_params, keyid) = parse_signature_input(signature_input)?;
    let _ = keyid;

    let signature = options
        .headers
        .get("Signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HttpSignatureError::Validation("Missing Signature header".to_string()))?;

    let component_refs: Vec<&str> = components.iter().map(String::as_str).collect();
    let signature_base =
        signature_base_from_params(options.request, &component_refs, &signature_params);

    let signature_bytes = STANDARD
        .decode(signature_bytes(signature))
        .map_err(|_| HttpSignatureError::Validation("Base64 decode failed".to_string()))?;

    let signature_bytes: [u8; 64] = signature_bytes
        .try_into()
        .map_err(|_| HttpSignatureError::Validation("Invalid signature length".to_string()))?;
    let signature = Signature::from_bytes(&signature_bytes);

    options
        .public_key
        .verify(signature_base.as_bytes(), &signature)
        .map_err(|_| HttpSignatureError::Validation("Signature verification failed".to_string()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_signature::{create_signature_headers, SignOptions};
    use ed25519_dalek::{SigningKey, VerifyingKey};
    use http::{HeaderMap, Method, Request, Uri};
    use rand::rngs::OsRng;

    #[test]
    fn test_signature_validation() {
        let mut request = Request::new(Some("test body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");
        request
            .headers_mut()
            .insert("Content-Type", "application/json".parse().unwrap());

        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = VerifyingKey::from(&signing_key);

        let options = SignOptions::new(&request, &signing_key, "test-key".to_string());
        let signature_headers = create_signature_headers(options).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Signature", signature_headers.signature.parse().unwrap());
        headers.insert(
            "Signature-Input",
            signature_headers.signature_input.parse().unwrap(),
        );

        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        assert!(validate_signature(options).is_ok());
    }

    #[test]
    fn test_missing_signature_input_header() {
        let mut request = Request::new(Some("body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = VerifyingKey::from(&signing_key);

        let headers = HeaderMap::new();
        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        let err = validate_signature(options).unwrap_err();
        match err {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Missing Signature-Input header");
            }
            _ => panic!("unexpected error type"),
        }
    }

    #[test]
    fn test_missing_signature_header() {
        let mut request = Request::new(Some("body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let options = SignOptions::new(&request, &signing_key, "k".to_string());
        let sig = create_signature_headers(options).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Signature-Input", sig.signature_input.parse().unwrap());

        let verifying_key = VerifyingKey::from(&signing_key);
        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        let err = validate_signature(options).unwrap_err();
        match err {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Missing Signature header");
            }
            _ => panic!("unexpected error type"),
        }
    }

    #[test]
    fn test_base64_decode_failed() {
        let mut request = Request::new(Some("body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let options = SignOptions::new(&request, &signing_key, "k".to_string());
        let sig = create_signature_headers(options).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Signature-Input", sig.signature_input.parse().unwrap());
        headers.insert("Signature", "%%%".parse().unwrap());

        let verifying_key = VerifyingKey::from(&signing_key);
        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        let err = validate_signature(options).unwrap_err();
        match err {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Base64 decode failed");
            }
            _ => panic!("unexpected error type"),
        }
    }

    #[test]
    fn test_invalid_signature_length() {
        let mut request = Request::new(Some("body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let options = SignOptions::new(&request, &signing_key, "k".to_string());
        let sig = create_signature_headers(options).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Signature-Input", sig.signature_input.parse().unwrap());
        headers.insert("Signature", "aGVsbG8=".parse().unwrap()); // "hello"

        let verifying_key = VerifyingKey::from(&signing_key);
        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        let err = validate_signature(options).unwrap_err();
        match err {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Invalid signature length");
            }
            _ => panic!("unexpected error type"),
        }
    }

    #[test]
    fn test_signature_verification_failed() {
        let mut request = Request::new(Some("body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");
        request
            .headers_mut()
            .insert("Content-Type", "application/json".parse().unwrap());

        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = VerifyingKey::from(&signing_key);

        let options = SignOptions::new(&request, &signing_key, "k".to_string());
        let sig = create_signature_headers(options).unwrap();

        // Tamper with request after signing to force verification failure
        *request.uri_mut() = Uri::from_static("http://example.com/changed");

        let mut headers = HeaderMap::new();
        headers.insert("Signature-Input", sig.signature_input.parse().unwrap());
        headers.insert("Signature", sig.signature.parse().unwrap());

        let options = ValidationOptions::new(&request, &headers, &verifying_key);
        let err = validate_signature(options).unwrap_err();
        match err {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Signature verification failed");
            }
            _ => panic!("unexpected error type"),
        }
    }
}
