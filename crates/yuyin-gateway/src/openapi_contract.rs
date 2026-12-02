//! Contract tests: real router responses are validated against `api/openapi.yaml`
//! (`TEST_PLAN` RS-36 to RS-38). The validator covers the JSON Schema subset the file uses
//! (`$ref`, `type`, `enum`, `required`, `properties`, `items`, length and range bounds, the
//! `uri` format) and is strict: a property the schema does not document is a failure, so a
//! handler that drifts from the contract fails here. A status code the handler returns but the
//! file does not document for that operation is a failure too.

use axum::http::{Method, StatusCode};
use serde_json::Value;

use crate::rest::test_support::{app, get_json, post_json, token};

fn spec() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../api/openapi.yaml");
    let text = std::fs::read_to_string(path).unwrap();
    serde_yaml_ng::from_str(&text).unwrap()
}

/// Follows a `{"$ref": "#/a/b"}` chain to the object it names.
fn resolve<'a>(spec: &'a Value, mut node: &'a Value) -> &'a Value {
    while let Some(reference) = node.get("$ref").and_then(Value::as_str) {
        let pointer = reference.strip_prefix('#').unwrap();
        node = spec.pointer(pointer).unwrap();
    }
    node
}

/// The JSON schema of `operation`'s `status` response, or an error if it is not documented.
fn response_schema<'a>(
    spec: &'a Value,
    path: &str,
    method: &Method,
    status: StatusCode,
) -> Result<&'a Value, String> {
    let operation = spec["paths"][path][method.as_str().to_lowercase()].clone();
    if operation.is_null() {
        return Err(format!("{method} {path} is not in the OpenAPI file"));
    }
    let response = spec["paths"][path][method.as_str().to_lowercase()]["responses"]
        .get(status.as_str())
        .ok_or_else(|| format!("{method} {path} does not document {status}"))?;
    Ok(&resolve(spec, response)["content"]["application/json"]["schema"])
}

fn request_schema<'a>(spec: &'a Value, path: &str) -> &'a Value {
    &resolve(spec, &spec["paths"][path]["post"]["requestBody"])["content"]["application/json"]
        ["schema"]
}

fn validate(spec: &Value, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let schema = resolve(spec, schema);
    if schema.is_null() {
        return Err(format!("{at}: no schema"));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            return Err(format!("{at}: {value} not in enum {allowed:?}"));
        }
    }
    let kind = schema.get("type").and_then(Value::as_str);
    let type_ok = match kind {
        Some("string") => value.is_string(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("array") => value.is_array(),
        Some("object") => value.is_object(),
        _ => true,
    };
    if !type_ok {
        return Err(format!("{at}: expected {kind:?}, got {value}"));
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count() as u64;
        if schema
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| len < m)
        {
            return Err(format!("{at}: shorter than minLength"));
        }
        if schema
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| len > m)
        {
            return Err(format!("{at}: longer than maxLength"));
        }
        if schema.get("format").and_then(Value::as_str) == Some("uri") && !s.contains("://") {
            return Err(format!("{at}: {s:?} is not a URI"));
        }
    }
    if let (Some(n), Some(max)) = (
        value.as_f64(),
        schema.get("maximum").and_then(Value::as_f64),
    ) {
        if n > max {
            return Err(format!("{at}: above maximum"));
        }
    }
    if let (Some(n), Some(min)) = (
        value.as_f64(),
        schema.get("minimum").and_then(Value::as_f64),
    ) {
        if n < min {
            return Err(format!("{at}: below minimum"));
        }
    }
    if let (Some(items), Some(item_schema)) = (value.as_array(), schema.get("items")) {
        for (i, item) in items.iter().enumerate() {
            validate(spec, item_schema, item, &format!("{at}[{i}]"))?;
        }
    }
    if let Some(object) = value.as_object() {
        for required in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = required.as_str().unwrap();
            if !object.contains_key(name) {
                return Err(format!("{at}: missing required `{name}`"));
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, member) in object {
                let property = properties
                    .get(name)
                    .ok_or_else(|| format!("{at}: undocumented property `{name}`"))?;
                validate(spec, property, member, &format!("{at}.{name}"))?;
            }
        }
    }
    Ok(())
}

fn check(spec: &Value, path: &str, method: &Method, status: StatusCode, body: &Value) {
    let schema = response_schema(spec, path, method, status).unwrap();
    if let Err(e) = validate(spec, schema, body, "$") {
        panic!("{method} {path} {status}: {e}\nbody: {body}");
    }
}

#[test]
fn unit_gateway_openapi_validator_rejects_drift() {
    let spec = spec();
    let voice = serde_json::json!({"#": 1});
    let schema = &spec["components"]["schemas"]["Voice"];
    assert!(validate(&spec, schema, &voice, "$").is_err());
    let ok = serde_json::json!({
        "id": "a", "display_name": "A", "languages": ["hi"], "gender": "female",
        "style": "neutral", "sample_url": "https://x.test/a.opus", "visibility": "public"
    });
    assert!(validate(&spec, schema, &ok, "$").is_ok());
    let mut extra = ok.clone();
    extra["surprise"] = Value::Bool(true);
    assert!(validate(&spec, schema, &extra, "$").is_err());
    let mut bad_url = ok;
    bad_url["sample_url"] = Value::from("not a uri");
    assert!(validate(&spec, schema, &bad_url, "$").is_err());
}

#[tokio::test]
async fn contract_gateway_voices_list_matchesopenapi() {
    let spec = spec();
    let app = app();
    let a = token("a");
    let (status, body) = get_json(&app, "/v1/voices", Some(&a)).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(body["voices"].as_array().unwrap().len(), 0);
    check(&spec, "/v1/voices", &Method::GET, status, &body);
    let (status, body) = get_json(&app, "/v1/voices?language=hi", Some(&a)).await;
    check(&spec, "/v1/voices", &Method::GET, status, &body);
    let (status, body) = get_json(&app, "/v1/voices?language=fr", Some(&a)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    check(&spec, "/v1/voices", &Method::GET, status, &body);
    let (status, body) = get_json(&app, "/v1/voices", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    check(&spec, "/v1/voices", &Method::GET, status, &body);
}

#[tokio::test]
async fn contract_gateway_voices_get_matchesopenapi() {
    let spec = spec();
    let app = app();
    let a = token("a");
    let (status, body) = get_json(&app, "/v1/voices/hi-f-one", Some(&a)).await;
    assert_eq!(status, StatusCode::OK);
    check(&spec, "/v1/voices/{id}", &Method::GET, status, &body);
    let (status, body) = get_json(&app, "/v1/voices/nope", Some(&a)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    check(&spec, "/v1/voices/{id}", &Method::GET, status, &body);
    let (status, body) = get_json(&app, "/v1/voices/hi-f-one", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    check(&spec, "/v1/voices/{id}", &Method::GET, status, &body);
}

#[tokio::test]
async fn contract_gateway_normalize_request_matchesopenapi() {
    let spec = spec();
    let a = token("a");
    let path = "/v1/normalize";
    let request = request_schema(&spec, path);
    let long = serde_json::json!({ "text": "a".repeat(5001) }).to_string();
    let cases: [(&str, StatusCode); 6] = [
        (r#"{"text":"₹12,450","language":"hi"}"#, StatusCode::OK),
        (r#"{"text":"Hello"}"#, StatusCode::OK),
        ("{", StatusCode::BAD_REQUEST),
        (&long, StatusCode::PAYLOAD_TOO_LARGE),
        (
            r#"{"text":"x","language":"fr"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (r#"{"text":"x"}"#, StatusCode::OK),
    ];
    let app = app();
    for (body, expected) in cases {
        // Requests that the contract says are valid must validate against the schema.
        if expected == StatusCode::OK {
            let parsed: Value = serde_json::from_str(body).unwrap();
            validate(&spec, request, &parsed, "$request").unwrap();
        }
        let (status, _, response) = post_json(&app, path, Some(&a), body).await;
        assert_eq!(status, expected, "{body:.40}");
        check(&spec, path, &Method::POST, status, &response);
    }
    let (status, _, response) = post_json(&app, path, None, r#"{"text":"x"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    check(&spec, path, &Method::POST, status, &response);
    // Exhaust the limit (the six calls above with key a were counted).
    for _ in 0..54 {
        post_json(&app, path, Some(&a), r#"{"text":"x"}"#).await;
    }
    let (status, headers, response) = post_json(&app, path, Some(&a), r#"{"text":"x"}"#).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key("retry-after"));
    check(&spec, path, &Method::POST, status, &response);
}

#[tokio::test]
async fn contract_gateway_speech_matchesopenapi() {
    use http_body_util::BodyExt;
    use yuyin_engine::fake::FakeConfig;

    use crate::errors::{ApiError, ErrorCode};
    use crate::speech::test_support::Rig;

    let spec = spec();
    let path = "/v1/speech";
    let ok = &spec["paths"][path]["post"]["responses"]["200"];
    let rig = Rig::fake(FakeConfig::default());
    let request = request_schema(&spec, path);
    // Success: every format returns a documented content type and the documented headers.
    for format in ["opus", "pcm", "wav"] {
        let body = serde_json::json!({"text": "नमस्ते", "voice": "hi-f-one", "format": format});
        validate(&spec, request, &body, "$request").unwrap();
        let res = rig.post(&body.to_string(), false).await;
        assert_eq!(res.status(), StatusCode::OK);
        let content_type = res.headers()["content-type"].to_str().unwrap().to_owned();
        assert!(
            ok["content"].get(&content_type).is_some(),
            "{content_type} is not a documented content type"
        );
        for name in ok["headers"].as_object().unwrap().keys() {
            assert!(
                res.headers().contains_key(name.as_str()),
                "missing header {name}"
            );
        }
        drop(res.into_body().collect().await.unwrap());
    }
    // Errors: each documented status returns an `Error` body.
    let a = token("a");
    let long = serde_json::json!({"text": "a".repeat(5001), "voice": "hi-f-one"}).to_string();
    let cases: [(&str, Option<&str>, StatusCode); 6] = [
        ("{", Some(&a), StatusCode::BAD_REQUEST),
        (
            r#"{"text":"x","voice":"hi-f-one"}"#,
            None,
            StatusCode::UNAUTHORIZED,
        ),
        (&long, Some(&a), StatusCode::PAYLOAD_TOO_LARGE),
        (
            r#"{"text":"x","voice":"nope"}"#,
            Some(&a),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            r#"{"text":"x","voice":"hi-f-broken"}"#,
            Some(&a),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            r#"{"text":"x","voice":"hi-f-one","language":"fr"}"#,
            Some(&a),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (body, auth, expected) in cases {
        let res = rig.post_as(auth, body, false).await;
        assert_eq!(res.status(), expected, "{body:.40}");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap();
        check(&spec, path, &Method::POST, expected, &value);
    }
    for (code, status) in [
        (ErrorCode::InsufficientCredits, StatusCode::PAYMENT_REQUIRED),
        (ErrorCode::KeyRestricted, StatusCode::FORBIDDEN),
        (ErrorCode::AtCapacity, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        *rig.recorder.deny.lock().unwrap() =
            Some(ApiError::new(code, "Refused.").with_retry_after(2));
        let res = rig
            .post_as(Some(&a), r#"{"text":"x","voice":"hi-f-one"}"#, false)
            .await;
        assert_eq!(res.status(), status);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap();
        check(&spec, path, &Method::POST, status, &value);
    }
    *rig.recorder.deny.lock().unwrap() = None;
    // 429 comes from the limiter: 20 calls per second per key.
    let b = token("b");
    let mut limited = None;
    for _ in 0..21 {
        let res = rig
            .post_as(Some(&b), r#"{"text":"x","voice":"hi-f-one"}"#, false)
            .await;
        if res.status() == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(res);
            break;
        }
    }
    let res = limited.expect("429 within 21 calls");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap();
    check(
        &spec,
        path,
        &Method::POST,
        StatusCode::TOO_MANY_REQUESTS,
        &value,
    );
}
