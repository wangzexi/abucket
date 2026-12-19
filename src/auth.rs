use std::{
    collections::HashSet,
    time::{Duration, SystemTime},
};

use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{
        PercentEncodingMode, SignableBody, SignableRequest, SigningParams, SigningSettings,
        UriPathNormalizationMode, sign,
    },
    sign::v4,
};
use axum::http::{HeaderMap, Method, Uri, header};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::ServiceConfig;

pub(crate) const ANONYMOUS: &str = "anonymous";
const SIGNED_CHUNKS: &str = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";

pub(crate) fn authenticate<'a>(
    config: &'a ServiceConfig,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> Option<&'a str> {
    // Query-signed requests are not supported. Never treat one as unsigned.
    if uri.query().is_some_and(|query| {
        crate::parse_query(query).keys().any(|key| {
            key.eq_ignore_ascii_case("X-Amz-Signature")
                || key.eq_ignore_ascii_case("X-Amz-Credential")
                || key.eq_ignore_ascii_case("X-Amz-Algorithm")
        })
    }) {
        return None;
    }

    let mut auth_headers = headers.get_all(header::AUTHORIZATION).iter();
    let Some(auth) = auth_headers.next() else {
        return Some(ANONYMOUS);
    };
    if auth_headers.next().is_some() {
        return None;
    }
    let (scheme, value) = auth.to_str().ok()?.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("Basic") {
        let credentials = STANDARD.decode(value).ok()?;
        let (id, supplied) = std::str::from_utf8(&credentials).ok()?.split_once(':')?;
        let (id, secret) = user_secret(config, id)?;
        // Compare fixed-size digests so different lengths take the same comparison path.
        let actual = Sha256::digest(secret.as_bytes());
        let supplied = Sha256::digest(supplied.as_bytes());
        return bool::from(actual.ct_eq(&supplied)).then_some(id);
    }
    if scheme == "AWS4-HMAC-SHA256" {
        return verify_s3(config, method, uri, headers, body, value);
    }
    None
}

fn user_secret<'a>(config: &'a ServiceConfig, id: &str) -> Option<(&'a str, String)> {
    let user = config
        .users
        .iter()
        .find(|user| user.enabled && user.access_key_id == id)?;
    Some((&user.access_key_id, user.resolved_secret().ok()??))
}

fn verify_s3<'a>(
    config: &'a ServiceConfig,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
    auth: &str,
) -> Option<&'a str> {
    let mut query_keys = HashSet::new();
    if uri.query().is_some_and(|query| {
        query
            .split('&')
            .filter(|part| !part.is_empty())
            .any(|part| {
                let name = part.split_once('=').map_or(part, |(name, _)| name);
                !query_keys.insert(crate::decode_query_component(name))
            })
    }) {
        return None;
    }

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;
    for field in auth.split(',') {
        let (name, value) = field.trim().split_once('=')?;
        match name {
            "Credential" if credential.is_none() => credential = Some(value),
            "SignedHeaders" if signed_headers.is_none() => signed_headers = Some(value),
            "Signature" if signature.is_none() => signature = Some(value),
            _ => return None,
        }
    }
    let mut scope = credential?.split('/');
    let (id, date, region) = (scope.next()?, scope.next()?, scope.next()?);
    if scope.next()? != "s3"
        || scope.next()? != "aws4_request"
        || scope.next().is_some()
        || region.is_empty()
        || !region
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
    {
        return None;
    }
    let signature = signature?;
    if signature.len() != 64 {
        return None;
    }

    let signed_headers = signed_headers?.split(';').collect::<Vec<_>>();
    if signed_headers.windows(2).any(|pair| pair[0] >= pair[1])
        || !signed_headers.contains(&"host")
        || !signed_headers.contains(&"x-amz-date")
        || signed_headers.contains(&"authorization")
        || headers.contains_key("x-amz-security-token")
    {
        return None;
    }

    let amz_date = single_header(headers, "x-amz-date")?;
    let timestamp = chrono::NaiveDateTime::parse_from_str(amz_date, "%Y%m%dT%H%M%SZ").ok()?;
    if timestamp.format("%Y%m%dT%H%M%SZ").to_string() != amz_date || amz_date.get(..8)? != date {
        return None;
    }
    let timestamp: SystemTime = timestamp.and_utc().into();
    let now = SystemTime::now();
    if now
        .duration_since(timestamp)
        .unwrap_or_else(|err| err.duration())
        > Duration::from_secs(900)
    {
        return None;
    }
    let (id, secret) = user_secret(config, id)?;

    let payload_hash = single_header(headers, "x-amz-content-sha256")?;
    let signable_body = match payload_hash {
        SIGNED_CHUNKS => SignableBody::Precomputed(SIGNED_CHUNKS.to_string()),
        "UNSIGNED-PAYLOAD" => SignableBody::UnsignedPayload,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER" => SignableBody::StreamingUnsignedPayloadTrailer,
        hash if hash.len() == 64 && hex::encode(Sha256::digest(body)) == hash => {
            SignableBody::Precomputed(hash.to_string())
        }
        _ => return None,
    };

    let host = if headers.contains_key(header::HOST) {
        single_header(headers, "host")?
    } else {
        uri.authority()?.as_str()
    };
    let mut signable_headers = vec![("host", host)];
    for name in signed_headers
        .iter()
        .copied()
        .filter(|name| *name != "host")
    {
        let mut values = headers.get_all(name).iter().peekable();
        values.peek()?;
        for value in values {
            signable_headers.push((name, value.to_str().ok()?));
        }
    }

    let chunk_key = (payload_hash == SIGNED_CHUNKS)
        .then(|| v4::generate_signing_key(&secret, timestamp, region, "s3"));
    let identity = Credentials::new(id, secret, None, None, "abucket").into();
    let mut settings = SigningSettings::default();
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    settings.excluded_headers = Some(Vec::new());
    let params: SigningParams<'_> = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("s3")
        .time(timestamp)
        .settings(settings)
        .build()
        .ok()?
        .into();
    let target = uri.path_and_query()?.as_str();
    let uri = format!("https://{host}{target}");
    let request = SignableRequest::new(
        method.as_str(),
        uri,
        signable_headers.into_iter(),
        signable_body,
    )
    .ok()?;
    let signed = sign(request, &params).ok()?;
    if !bool::from(signed.signature().as_bytes().ct_eq(signature.as_bytes())) {
        return None;
    }

    if let Some(key) = chunk_key {
        let length_header = "x-amz-decoded-content-length";
        if !signed_headers.contains(&length_header) {
            return None;
        }
        let decoded_length = single_header(headers, length_header)?.parse().ok()?;
        let scope = format!("{date}/{region}/s3/aws4_request");
        verify_signed_chunks(
            body,
            key.as_ref(),
            amz_date,
            &scope,
            signature,
            decoded_length,
        )?;
    }
    Some(id)
}

fn verify_signed_chunks<'a>(
    mut body: &'a [u8],
    key: &[u8],
    amz_date: &str,
    scope: &str,
    mut previous_signature: &'a str,
    mut decoded_remaining: usize,
) -> Option<()> {
    // AWS S3 SigV4 streaming binds each chunk to the preceding signature,
    // including the zero-length final chunk. The SDK supplies the SigV4 MAC.
    let empty_hash = hex::encode(Sha256::digest([]));
    loop {
        let line_end = body.iter().take(128).position(|byte| *byte == b'\r')?;
        let line = std::str::from_utf8(body.get(..line_end)?).ok()?;
        let (length, signature) = line.split_once(";chunk-signature=")?;
        let length = usize::from_str_radix(length, 16).ok()?;
        let data = body.get(line_end..)?.strip_prefix(b"\r\n")?;
        let (chunk, rest) = data.split_at_checked(length)?;
        body = rest.strip_prefix(b"\r\n")?;
        decoded_remaining = decoded_remaining.checked_sub(length)?;
        let chunk_hash = hex::encode(Sha256::digest(chunk));
        let to_sign = format!(
            "AWS4-HMAC-SHA256-PAYLOAD\n{amz_date}\n{scope}\n{previous_signature}\n{empty_hash}\n{chunk_hash}"
        );
        let expected = v4::calculate_signature(key, to_sign.as_bytes());
        if !bool::from(expected.as_bytes().ct_eq(signature.as_bytes())) {
            return None;
        }
        if length == 0 {
            return (decoded_remaining == 0 && body.is_empty()).then_some(());
        }
        previous_signature = signature;
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sigv4::http_request::PayloadChecksumKind;

    #[test]
    fn s3_request_requires_a_valid_signature_and_payload() {
        let config = crate::config::parse_config_yaml(
            b"users:\n  - access_key_id: writer\n    secret_access_key: fixture-writer-secret\n",
        )
        .unwrap();
        let mut request = axum::http::Request::put("http://localhost/abucket/test%20data")
            .body(())
            .unwrap();
        let body = b"fixture payload";
        let identity =
            Credentials::new("writer", "fixture-writer-secret", None, None, "test").into();
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region("us-east-1")
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .unwrap()
            .into();
        let outgoing = SignableRequest::new(
            "PUT",
            request.uri().to_string(),
            std::iter::empty(),
            SignableBody::Bytes(body),
        )
        .unwrap();
        let (instructions, _) = sign(outgoing, &params).unwrap().into_parts();
        instructions.apply_to_request_http1x(&mut request);

        let resolve = |config, body| {
            authenticate(
                config,
                request.method(),
                request.uri(),
                request.headers(),
                body,
            )
        };
        assert_eq!(resolve(&config, body), Some("writer"));
        assert_eq!(resolve(&config, b"changed payload"), None);
        let mut disabled = config.clone();
        disabled.users[0].enabled = false;
        assert_eq!(resolve(&disabled, body), None);
    }

    #[test]
    fn s3_stream_requires_every_chunk_and_the_signed_terminator() {
        // The public AWS S3 SigV4 streaming example.
        let date = "20130524T000000Z";
        let timestamp: SystemTime = chrono::NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ")
            .unwrap()
            .and_utc()
            .into();
        let key = v4::generate_signing_key(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            timestamp,
            "us-east-1",
            "s3",
        );
        let seed = "4f232c4386841ef735655705268965c44a0e4690baa4adea153f7db9fa80a0a9";
        let first_header = b"10000;chunk-signature=ad80c730a21e5b8d04586a2213dd63b9a0e99e0e2307b0ade35a65485a288648\r\n";
        let mut body = first_header.to_vec();
        body.extend(std::iter::repeat_n(b'a', 64 * 1024));
        body.extend_from_slice(b"\r\n400;chunk-signature=0055627c9e194cb4542bae2aa5492e3c1575bbb81b612b7d234b86a503ef5497\r\n");
        body.extend(std::iter::repeat_n(b'a', 1024));
        body.extend_from_slice(b"\r\n");
        let data_end = body.len();
        body.extend_from_slice(b"0;chunk-signature=b6c6ea8a5354eaf15b3cb7646744f4275b71ea724fed81ceb9323e279d449df9\r\n\r\n");

        let verify = |body: &[u8]| {
            verify_signed_chunks(
                body,
                key.as_ref(),
                date,
                "20130524/us-east-1/s3/aws4_request",
                seed,
                66560,
            )
        };
        assert_eq!(verify(&body), Some(()));
        assert_eq!(verify(&body[..data_end]), None);
        body[first_header.len()] = b'b';
        assert_eq!(verify(&body), None);
    }
}
