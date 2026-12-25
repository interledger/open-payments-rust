use crate::http_signature::error::{HttpSignatureError, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use http::{HeaderMap, Request};

pub struct ValidationOptions<'a> {
    pub request: &'a Request<Option<String>>,
    pub headers: &'a HeaderMap,
    pub public_key: &'a VerifyingKey,
    /// Limits verification to signatures that name this key.
    /// When this is omitted and the request carries more than one signature,
    /// a signature that does not verify with this public key is ignored.
    pub key_id: Option<&'a str>,
}

impl<'a> ValidationOptions<'a> {
    pub fn new(
        request: &'a Request<Option<String>>,
        headers: &'a HeaderMap,
        public_key: &'a VerifyingKey,
    ) -> ValidationOptions<'a> {
        ValidationOptions {
            request,
            headers,
            public_key,
            key_id: None,
        }
    }

    pub fn with_key_id(mut self, key_id: &'a str) -> ValidationOptions<'a> {
        self.key_id = Some(key_id);
        self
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

struct SignatureInputMember {
    label: String,
    components: Vec<String>,
    keyid: String,
    alg: Option<String>,
    serialized: String,
}

fn split_dictionary_members(header: &str) -> Result<Vec<String>> {
    let mut members = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut depth = 0;
    let chars: Vec<char> = header.chars().collect();

    for (index, char) in chars.iter().enumerate() {
        if *char == '"' && (index == 0 || chars[index - 1] != '\\') {
            in_quotes = !in_quotes;
        } else if !in_quotes && *char == '(' {
            depth += 1;
        } else if !in_quotes && *char == ')' {
            depth -= 1;
            if depth < 0 {
                return Err(HttpSignatureError::Validation(
                    "Invalid signature dictionary".to_string(),
                ));
            }
        }

        if *char == ',' && !in_quotes && depth == 0 {
            let member = current.trim().to_string();
            if member.is_empty() {
                return Err(HttpSignatureError::Validation(
                    "Invalid signature dictionary".to_string(),
                ));
            }
            members.push(member);
            current.clear();
            continue;
        }
        current.push(*char);
    }

    if in_quotes || depth != 0 || current.trim().is_empty() {
        return Err(HttpSignatureError::Validation(
            "Invalid signature dictionary".to_string(),
        ));
    }
    members.push(current.trim().to_string());
    Ok(members)
}

fn parse_signature_input(signature_input: &str) -> Result<Vec<SignatureInputMember>> {
    let mut parsed = Vec::new();
    for member in split_dictionary_members(signature_input)? {
        let (label, serialized) = member
            .split_once('=')
            .ok_or_else(|| HttpSignatureError::Validation("Invalid signature input".to_string()))?;
        if label.is_empty()
            || parsed
                .iter()
                .any(|item: &SignatureInputMember| item.label == label)
        {
            return Err(HttpSignatureError::Validation(
                "Invalid signature input".to_string(),
            ));
        }

        let mut components = Vec::new();
        let mut created = None;
        let mut keyid = None;
        let mut alg = None;
        for part in serialized.split(';') {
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
        let keyid = keyid
            .ok_or_else(|| HttpSignatureError::Validation("Missing keyid field".to_string()))?;
        parsed.push(SignatureInputMember {
            label: label.to_string(),
            components,
            keyid,
            alg,
            serialized: serialized.to_string(),
        });
    }
    Ok(parsed)
}

fn signature_values(
    signature: &str,
    members: &[SignatureInputMember],
) -> Result<std::collections::HashMap<String, String>> {
    let signature = signature.trim();
    if !signature.contains("=:") {
        if members.len() == 1 {
            let mut values = std::collections::HashMap::new();
            values.insert(members[0].label.clone(), signature.to_string());
            return Ok(values);
        }
        return Err(HttpSignatureError::Validation(
            "Invalid signature dictionary".to_string(),
        ));
    }

    let mut values = std::collections::HashMap::new();
    for member in split_dictionary_members(signature)? {
        let (label, value) = member.split_once('=').ok_or_else(|| {
            HttpSignatureError::Validation("Invalid signature dictionary".to_string())
        })?;
        let value = value.trim();
        if label.is_empty()
            || values.contains_key(label)
            || !value.starts_with(':')
            || !value.ends_with(':')
            || value.len() < 3
        {
            return Err(HttpSignatureError::Validation(
                "Invalid signature dictionary".to_string(),
            ));
        }
        values.insert(label.to_string(), value[1..value.len() - 1].to_string());
    }
    Ok(values)
}

pub fn validate_signature(options: ValidationOptions<'_>) -> Result<()> {
    let signature_input = options
        .headers
        .get("Signature-Input")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            HttpSignatureError::Validation("Missing Signature-Input header".to_string())
        })?;

    let members = parse_signature_input(signature_input)?;
    let signature = options
        .headers
        .get("Signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HttpSignatureError::Validation("Missing Signature header".to_string()))?;
    let signatures = signature_values(signature, &members)?;

    // A single signature, or a caller that named the key, must verify.
    // With several signatures and no key id, keep the signature this key made.
    let must_verify = options.key_id.is_some() || members.len() == 1;
    let mut checked = 0;
    for member in &members {
        if options.key_id.is_some_and(|key_id| member.keyid != key_id) {
            continue;
        }
        if let Err(error) = verify_member(options.public_key, options.request, member, &signatures)
        {
            if must_verify {
                return Err(error);
            }
            continue;
        }
        checked += 1;
    }

    if checked == 0 {
        return Err(HttpSignatureError::Validation(
            "Signature verification failed".to_string(),
        ));
    }
    Ok(())
}

fn verify_member(
    public_key: &VerifyingKey,
    request: &Request<Option<String>>,
    member: &SignatureInputMember,
    signatures: &std::collections::HashMap<String, String>,
) -> Result<()> {
    if member.alg.as_deref().is_some_and(|alg| alg != "ed25519") {
        return Err(HttpSignatureError::Validation(
            "Signature algorithm does not match the key".to_string(),
        ));
    }
    let encoded = signatures
        .get(&member.label)
        .ok_or_else(|| HttpSignatureError::Validation("Missing Signature header".to_string()))?;
    let component_refs: Vec<&str> = member.components.iter().map(String::as_str).collect();
    let signature_base = signature_base_from_params(request, &component_refs, &member.serialized);
    let signature_bytes = STANDARD
        .decode(encoded)
        .map_err(|_| HttpSignatureError::Validation("Base64 decode failed".to_string()))?;
    let signature_bytes: [u8; 64] = signature_bytes
        .try_into()
        .map_err(|_| HttpSignatureError::Validation("Invalid signature length".to_string()))?;
    let signature = Signature::from_bytes(&signature_bytes);
    public_key
        .verify(signature_base.as_bytes(), &signature)
        .map_err(|_| HttpSignatureError::Validation("Signature verification failed".to_string()))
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

    #[test]
    fn test_multiple_signatures_verify_the_matching_key() {
        let mut request = Request::new(Some("test body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = VerifyingKey::from(&signing_key);
        let other_key = SigningKey::generate(&mut OsRng);

        let first = create_signature_headers(SignOptions::new(
            &request,
            &signing_key,
            "test-key".to_string(),
        ))
        .unwrap();
        let second = create_signature_headers(SignOptions::new(
            &request,
            &other_key,
            "other-key".to_string(),
        ))
        .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            "Signature-Input",
            format!(
                "{}, {}",
                first.signature_input,
                second.signature_input.replacen("sig1=", "sig2=", 1)
            )
            .parse()
            .unwrap(),
        );
        headers.insert(
            "Signature",
            format!(
                "{}, {}",
                first.signature,
                second.signature.replacen("sig1=", "sig2=", 1)
            )
            .parse()
            .unwrap(),
        );

        assert!(
            validate_signature(ValidationOptions::new(&request, &headers, &verifying_key)).is_ok()
        );

        let options =
            ValidationOptions::new(&request, &headers, &verifying_key).with_key_id("test-key");
        assert!(validate_signature(options).is_ok());

        let missing_key =
            ValidationOptions::new(&request, &headers, &verifying_key).with_key_id("missing-key");
        assert!(validate_signature(missing_key).is_err());
    }

    #[test]
    fn test_rejects_signature_alg_that_does_not_match_the_key() {
        let mut request = Request::new(Some("test body".to_string()));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("http://example.com");

        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = VerifyingKey::from(&signing_key);
        let signature_headers = create_signature_headers(SignOptions::new(
            &request,
            &signing_key,
            "test-key".to_string(),
        ))
        .unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            "Signature-Input",
            format!("{};alg=\"rsa-pss-sha512\"", signature_headers.signature_input)
                .parse()
                .unwrap(),
        );
        headers.insert("Signature", signature_headers.signature.parse().unwrap());

        let error = validate_signature(ValidationOptions::new(&request, &headers, &verifying_key))
            .unwrap_err();
        match error {
            HttpSignatureError::Validation(msg) => {
                assert_eq!(msg, "Signature algorithm does not match the key");
            }
            _ => panic!("unexpected error type"),
        }
    }
}
