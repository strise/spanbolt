//! PostgreSQL's `spanner.ml_predict_row(model_endpoint, args)` (#287). spanbolt reaches no Vertex
//! AI endpoint, so a call that passes validation ends as it does in Cloud Spanner for an endpoint
//! the database may not use: PERMISSION_DENIED. Under `--emulator-compat` it answers like the
//! emulator's default model, `{"Outcome": <bool>}` per instance from a hash of the instance
//! (`backend/query/ml/ml_predict_row_function.cc`, `model_evaluator.cc`). Cases:
//! `conformance/cases/pg/ml_predict_row.case`.

use serde_json::Value as Json;
use spanbolt_storage::{Code, Error, Result, Value, pg_jsonb};

use crate::func::{ScalarFn, Sig};
use crate::func_hash::fingerprint64;
use crate::types::Type;

pub fn lookup(sig: &Sig) -> Option<ScalarFn> {
    match (sig.name, sig.args) {
        ("ml_predict_row", [Type::String(_) | Type::PgJsonb, Type::PgJsonb]) => {
            let production = !sig.emulator_compat;
            Some(crate::func::f(move |_, a| {
                predict_row(&a[0], &a[1], production)
            }))
        }
        _ => None,
    }
}

const ENDPOINT: &str = "model_endpoint";
const ARGS: &str = "args";

fn invalid(m: String) -> Error {
    Error::invalid_argument(m)
}

/// `ModelEndpoint`: one endpoint or a list, and the batch size.
#[derive(Default)]
struct ModelEndpoint {
    endpoint: String,
    endpoints: Vec<String>,
    default_batch_size: Option<i64>,
}

fn predict_row(endpoint: &Value, args: &Value, production: bool) -> Result<Value> {
    let model = match endpoint {
        Value::Null => {
            return Err(invalid(format!(
                "The `{ENDPOINT}` argument to ML_PREDICT_ROW cannot be NULL"
            )));
        }
        Value::String(s) => ModelEndpoint {
            endpoint: s.to_string(),
            ..ModelEndpoint::default()
        },
        Value::PgJsonb(j) => endpoint_from_jsonb(j)?,
        _ => return Err(Error::internal("bad ml_predict_row model_endpoint")),
    };
    validate(&model, production)?;
    // Cloud Spanner checks every endpoint before it looks at the arguments.
    let target = if production {
        let mut last = String::new();
        let specs = if model.endpoints.is_empty() {
            std::slice::from_ref(&model.endpoint)
        } else {
            &model.endpoints[..]
        };
        for spec in specs {
            last = resource_name(spec).ok_or_else(|| {
                invalid(format!(
                    "The {ENDPOINT} argument passed to ML_PREDICT_ROW function contains an \
                     invalid endpoint specification: `{spec}`"
                ))
            })?;
        }
        Some(last)
    } else {
        None
    };
    let instances = match args {
        Value::Null => {
            return Err(invalid(format!(
                "The `{ARGS}` argument to ML_PREDICT_ROW cannot be NULL"
            )));
        }
        Value::PgJsonb(j) => instances(j)?,
        _ => return Err(Error::internal("bad ml_predict_row args")),
    };
    if instances.is_empty() {
        return Err(invalid(format!(
            "The {ARGS} argument passed to ML_PREDICT_ROW function must contain 'instances'"
        )));
    }
    if let Some(target) = target {
        // A publisher's model (Gemini) takes a prompt per instance.
        if target.contains("/publishers/") && !instances.iter().all(is_prompt) {
            return Err(invalid(format!(
                "Invalid input passed to endpoint '{target}'. Expected a single string field \
                 named 'prompt'"
            )));
        }
        // Cloud Spanner names the last endpoint it tried.
        return Err(Error::new(
            Code::PermissionDenied,
            format!(
                "Access to Vertex AI endpoint {target} was denied. Please see Vertex AI error \
                 log for details."
            ),
        ));
    }
    let predictions: Vec<String> = instances
        .iter()
        .map(|i| format!("{{\"Outcome\": {}}}", fingerprint(i).is_multiple_of(2)))
        .collect();
    let text = format!("{{\"predictions\": [{}]}}", predictions.join(", "));
    pg_jsonb::normalize(&text)
        .map(|j| Value::PgJsonb(j.into()))
        .map_err(|_| Error::internal("ml_predict_row built invalid jsonb"))
}

fn parse(j: &str) -> Result<Json> {
    serde_json::from_str(j).map_err(|_| Error::internal("invalid jsonb value"))
}

fn not_object(arg: &str) -> Error {
    invalid(format!(
        "The `{arg}` argument to ML_PREDICT_ROW function must be a JSON object"
    ))
}

fn unexpected_type(arg: &str, key: &str, ty: &str) -> Error {
    invalid(format!(
        "The `{arg}` argument to ML_PREDICT_ROW function expects key `{key}` to contain value of \
         type `{ty}`"
    ))
}

fn unexpected_key(arg: &str, key: &str) -> Error {
    invalid(format!(
        "The `{arg}` argument to ML_PREDICT_ROW function does not support key: `{key}`"
    ))
}

/// `ModelEndpoint::FromJsonb`: keys are matched case-insensitively.
fn endpoint_from_jsonb(j: &str) -> Result<ModelEndpoint> {
    let Json::Object(members) = parse(j)? else {
        return Err(not_object(ENDPOINT));
    };
    let mut out = ModelEndpoint::default();
    for (key, value) in &members {
        match key.to_ascii_lowercase().as_str() {
            "endpoint" => match value {
                Json::String(s) => out.endpoint = s.clone(),
                _ => return Err(unexpected_type(ENDPOINT, key, "string")),
            },
            "endpoints" => {
                let items = value.as_array().filter(|a| a.iter().all(Json::is_string));
                let Some(items) = items else {
                    return Err(unexpected_type(ENDPOINT, key, "array of strings"));
                };
                out.endpoints
                    .extend(items.iter().filter_map(|s| s.as_str().map(str::to_string)));
            }
            "default_batch_size" => match value.as_i64() {
                Some(n) => out.default_batch_size = Some(n),
                None => return Err(unexpected_type(ENDPOINT, key, "integer")),
            },
            _ => return Err(unexpected_key(ENDPOINT, key)),
        }
    }
    Ok(out)
}

/// `ModelEndpoint::Validate`. Cloud Spanner allows batches of up to 10, the emulator 250.
fn validate(m: &ModelEndpoint, production: bool) -> Result<()> {
    if m.endpoint.is_empty() && m.endpoints.is_empty() {
        return Err(invalid(format!(
            "The {ENDPOINT} argument passed to ML_PREDICT_ROW function must specify either \
             'endpoint' or 'endpoints'"
        )));
    }
    if !m.endpoint.is_empty() && !m.endpoints.is_empty() {
        return Err(invalid(format!(
            "The {ENDPOINT} argument passed to ML_PREDICT_ROW function cannot specify both \
             'endpoint' and 'endpoints'"
        )));
    }
    let max = if production { 10 } else { 250 };
    match m.default_batch_size {
        Some(n) if n <= 0 || n > max => Err(invalid(format!(
            "The {ENDPOINT} argument passed to ML_PREDICT_ROW function contains \
             'default_batch_size' with value of `{n} outside` of allowed range [1, {max}]"
        ))),
        _ => Ok(()),
    }
}

/// The Vertex AI resource an endpoint specification names, as Cloud Spanner accepts them:
/// `projects/P/locations/L/endpoints/E` or `projects/P/locations/L/publishers/U/models/M`
/// (a `:method` suffix is dropped), alone, after `//aiplatform.googleapis.com/`, or after
/// `https://L-aiplatform.googleapis.com/v1/` for the same location `L`.
fn resource_name(spec: &str) -> Option<String> {
    let (host_location, path) = if let Some(p) = spec.strip_prefix("//aiplatform.googleapis.com/") {
        (None, p)
    } else if let Some(rest) = spec.strip_prefix("https://") {
        let (host, p) = rest.split_once('/')?;
        let location = host.strip_suffix("-aiplatform.googleapis.com")?;
        (Some(location), p.strip_prefix("v1/")?)
    } else {
        (None, spec)
    };
    let path = path.split_once(':').map_or(path, |(p, _)| p);
    let parts: Vec<&str> = path.split('/').collect();
    let ok = matches!(
        parts.as_slice(),
        ["projects", _, "locations", _, "endpoints", _]
            | ["projects", _, "locations", _, "publishers", _, "models", _]
    );
    if !ok || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    if host_location.is_some_and(|l| l != parts[3]) {
        return None;
    }
    Some(path.to_string())
}

/// The instances of `args` (`ParseArgsJsonb`); `parameters` is accepted and unused.
fn instances(j: &str) -> Result<Vec<Json>> {
    let Json::Object(members) = parse(j)? else {
        return Err(not_object(ARGS));
    };
    let mut out = Vec::new();
    for (key, value) in members {
        match key.to_ascii_lowercase().as_str() {
            "instances" => match value {
                Json::Array(items) => out.extend(items),
                _ => return Err(unexpected_type(ARGS, &key, "array of objects")),
            },
            "parameters" => {}
            _ => return Err(unexpected_key(ARGS, &key)),
        }
    }
    Ok(out)
}

fn is_prompt(instance: &Json) -> bool {
    matches!(instance, Json::Object(m) if m.len() == 1
        && m.get("prompt").is_some_and(Json::is_string))
}

/// `RemoteUdfProtocol::Fingerprint` of a JSON value: the sum of its leaves' fingerprints.
fn fingerprint(j: &Json) -> u64 {
    match j {
        Json::Null => 0,
        Json::Bool(b) => fingerprint_u64(u64::from(*b)),
        // farmhash's `Fingerprint(uint64_t)` of the number converted to an integer.
        Json::Number(n) => fingerprint_u64(double_to_u64(n.as_f64().unwrap_or(0.0))),
        Json::String(s) => fingerprint64(s.as_bytes()),
        Json::Array(items) => items
            .iter()
            .fold(0u64, |acc, i| acc.wrapping_add(fingerprint(i))),
        Json::Object(m) => m
            .values()
            .fold(0u64, |acc, v| acc.wrapping_add(fingerprint(v))),
    }
}

/// C++'s `double` to `uint64_t` conversion as x86-64 compiles it: through a signed conversion
/// below 2^63.
fn double_to_u64(x: f64) -> u64 {
    if x >= 9_223_372_036_854_775_808.0 {
        x as u64
    } else {
        (x as i64) as u64
    }
}

/// farmhash's `Fingerprint(uint64_t)`.
fn fingerprint_u64(x: u64) -> u64 {
    const K_MUL: u64 = 0x9ddf_ea08_eb38_2d69;
    let mut b = x.wrapping_mul(K_MUL);
    b ^= b >> 44;
    b = b.wrapping_mul(K_MUL);
    b ^= b >> 41;
    b.wrapping_mul(K_MUL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_specifications() {
        let e = "projects/p/locations/us-central1/endpoints/e";
        assert_eq!(resource_name(e).as_deref(), Some(e));
        for ok in [
            "//aiplatform.googleapis.com/projects/p/locations/us-central1/endpoints/e",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/e",
            "projects/p/locations/us-central1/endpoints/e:predict",
        ] {
            assert_eq!(resource_name(ok).as_deref(), Some(e), "{ok}");
        }
        for bad in [
            "nope",
            "",
            "projects/p/locations/us-central1/endpoints/",
            "projects/p/endpoints/e",
            "http://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/e",
            "https://example.com/v1/projects/p/locations/us-central1/endpoints/e",
            "https://europe-west1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/e",
            "projects/p/locations/us-central1/endpoints/e/extra",
            " projects/p/locations/us-central1/endpoints/e",
            "PROJECTS/p/locations/us-central1/endpoints/e",
        ] {
            assert_eq!(resource_name(bad), None, "{bad}");
        }
    }

    /// The emulator's outcomes in `pg/ml_predict_row.case`.
    #[test]
    fn emulator_outcomes() {
        let outcome = |j: &str| fingerprint(&serde_json::from_str(j).unwrap()).is_multiple_of(2);
        assert!(!outcome(r#"{"x": 1}"#));
        assert!(outcome(r#"{"x": 2}"#));
        assert!(!outcome(r#"{"y": "a"}"#));
        assert!(!outcome(r#"{"z": true}"#));
        assert!(outcome(r#"{"w": null}"#));
        assert!(!outcome(r#"{"v": [1.5, 2]}"#));
        assert!(!outcome("3"));
        assert!(!outcome(r#""s""#));
        assert!(outcome(r#"{"prompt": "hi"}"#));
        assert!(!outcome(r#"{"prompt": "hi", "x": 1}"#));
    }
}
