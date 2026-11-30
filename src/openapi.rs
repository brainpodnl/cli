use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::Url;
use serde_json::{Value, json};

const EMBEDDED_OPENAPI: &str = include_str!("openapi.json");

const RESOURCE_SUBCOMMANDS: &[&str] = &["list", "get", "create", "replace", "delete", "variables"];

pub fn is_resource_path(path: &[String]) -> bool {
    match path {
        [resource] => resource == "resource",
        [resource, kind] => {
            resource == "resource" && !RESOURCE_SUBCOMMANDS.contains(&kind.as_str())
        }
        _ => false,
    }
}

/// Describes resource schemas. `endpoint` resolves the API endpoint and is only called when
/// `BRAINPOD_OPENAPI_URL` does not override the document URL.
pub async fn describe(path: &[String], endpoint: impl FnOnce() -> Result<String>) -> Result<Value> {
    let requested_kind = path.get(1).map(String::as_str);
    let url = openapi_url(std::env::var_os("BRAINPOD_OPENAPI_URL"), endpoint)?;
    let (spec, source) = load_spec(&url).await?;
    let resources = resource_schemas(&spec)?;

    if let Some(requested_kind) = requested_kind {
        let requested_kind = requested_kind.to_ascii_lowercase();
        let Some(resource) = resources
            .iter()
            .find(|resource| resource.kind.to_ascii_lowercase() == requested_kind)
        else {
            let available = resources
                .iter()
                .map(|resource| resource.kind.to_ascii_lowercase())
                .collect::<Vec<_>>();
            return Err(anyhow!(
                "unknown resource kind `{requested_kind}`; available resource kinds: {}",
                available.join(", ")
            ));
        };

        return Ok(json!({
            "schemaVersion": 1,
            "resource": resource.kind,
            "source": source,
            "sourceUrl": url,
            "schema": resource.schema,
            "variables": resource.variables,
            "notes": resource_notes(&resource.kind),
        }));
    }

    Ok(json!({
        "schemaVersion": 1,
        "source": source,
        "sourceUrl": url,
        "resources": resources.into_iter().map(|resource| json!({
            "kind": resource.kind,
            "schema": resource.schema,
            "variables": resource.variables,
            "notes": resource_notes(&resource.kind),
        })).collect::<Vec<_>>(),
    }))
}

async fn load_spec(url: &str) -> Result<(Value, &'static str)> {
    if let Ok(spec) = fetch_spec(url).await
        && resource_schemas(&spec).is_ok()
    {
        return Ok((spec, "remote"));
    }

    let embedded = serde_json::from_str(EMBEDDED_OPENAPI)
        .context("embedded Brainpod OpenAPI specification is invalid JSON")?;
    Ok((embedded, "embedded"))
}

async fn fetch_spec(url: &str) -> Result<Value> {
    let http = crate::http_client_builder()?
        .timeout(Duration::from_secs(5))
        .build()
        .context("failed to create OpenAPI client")?;
    let response = http
        .get(url)
        .send()
        .await
        .context("failed to fetch Brainpod OpenAPI specification")?
        .error_for_status()
        .context("Brainpod OpenAPI specification returned an error")?;
    response
        .json()
        .await
        .context("Brainpod OpenAPI specification is not valid JSON")
}

fn openapi_url(
    document_override: Option<std::ffi::OsString>,
    endpoint: impl FnOnce() -> Result<String>,
) -> Result<String> {
    if let Some(url) = document_override {
        let url = url
            .into_string()
            .map_err(|_| anyhow!("BRAINPOD_OPENAPI_URL is not valid UTF-8"))?;
        if url.trim().is_empty() {
            return Err(anyhow!("BRAINPOD_OPENAPI_URL cannot be empty"));
        }
        return Ok(url);
    }

    let mut url = Url::parse(&endpoint()?).context("invalid Brainpod API endpoint")?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("Brainpod API endpoint cannot be a base URL"))?;
        segments.pop_if_empty();
        segments.extend(["v1", "openapi.json"]);
    }
    Ok(url.to_string())
}

const VARIABLES_EXTENSION: &str = "x-brainpod-variables";

struct ResourceCatalog {
    kind: String,
    schema: Value,
    variables: Value,
}

/// Guidance for fields whose valid values are installation data rather than schema enums.
fn resource_notes(kind: &str) -> Vec<&'static str> {
    if kind.eq_ignore_ascii_case("Bucket") {
        vec![
            "spec.provider must be a provider `key` and spec.region one of that provider's `regions` from `brainpod storage providers`.",
        ]
    } else {
        Vec::new()
    }
}

fn resource_schemas(spec: &Value) -> Result<Vec<ResourceCatalog>> {
    let branches = spec
        .pointer("/components/schemas/ResourceInput/oneOf")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("OpenAPI specification has no ResourceInput schemas"))?;

    let resources = branches
        .iter()
        .filter_map(|branch| {
            let kind = branch
                .pointer("/properties/kind/const")
                .and_then(Value::as_str)?
                .to_owned();
            let mut schema = branch.clone();
            let variables = schema
                .as_object_mut()
                .and_then(|schema| schema.remove(VARIABLES_EXTENSION))
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([]));
            Some(ResourceCatalog {
                kind,
                schema,
                variables,
            })
        })
        .collect::<Vec<_>>();

    if resources.is_empty() {
        Err(anyhow!(
            "OpenAPI specification has no discoverable resource schemas"
        ))
    } else {
        Ok(resources)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        EMBEDDED_OPENAPI, is_resource_path, openapi_url, resource_notes, resource_schemas,
    };

    #[test]
    fn embedded_fallback_describes_bucket() {
        let spec: Value = serde_json::from_str(EMBEDDED_OPENAPI).unwrap();
        let resources = resource_schemas(&spec).unwrap();

        assert!(resources.iter().any(|resource| resource.kind == "Bucket"));
    }

    #[test]
    fn points_bucket_provider_and_region_at_storage_providers() {
        assert!(
            resource_notes("Bucket")
                .iter()
                .any(|note| note.contains("brainpod storage providers"))
        );
        assert!(resource_notes("App").is_empty());
    }

    #[test]
    fn recognizes_resource_schema_paths_without_shadowing_commands() {
        assert!(is_resource_path(&["resource".to_owned()]));
        assert!(is_resource_path(&["resource".to_owned(), "app".to_owned()]));
        assert!(!is_resource_path(&[
            "resource".to_owned(),
            "create".to_owned()
        ]));
    }

    #[test]
    fn treats_variables_as_a_subcommand_not_a_resource_kind() {
        assert!(!is_resource_path(&[
            "resource".to_owned(),
            "variables".to_owned()
        ]));
    }

    #[test]
    fn openapi_url_override_skips_endpoint_resolution() {
        assert_eq!(
            openapi_url(Some("https://schema.example/openapi.json".into()), || {
                panic!("endpoint must not be resolved")
            })
            .unwrap(),
            "https://schema.example/openapi.json"
        );
        assert_eq!(
            openapi_url(None, || Ok("https://api.example/".to_owned())).unwrap(),
            "https://api.example/v1/openapi.json"
        );
    }

    #[test]
    fn extracts_resource_schemas_from_openapi() {
        let spec = json!({
            "components": {
                "schemas": {
                    "ResourceInput": {
                        "oneOf": [
                            {"properties": {"kind": {"const": "App"}}},
                            {"properties": {"kind": {"const": "Disk"}}}
                        ]
                    }
                }
            }
        });

        let resources = resource_schemas(&spec).unwrap();

        assert_eq!(
            resources
                .iter()
                .map(|resource| resource.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["App", "Disk"]
        );
    }

    #[test]
    fn extracts_the_variable_catalog_out_of_the_schema() {
        let spec = json!({
            "components": {
                "schemas": {
                    "ResourceInput": {
                        "oneOf": [{
                            "properties": {"kind": {"const": "Postgres"}},
                            "x-brainpod-variables": [{
                                "name": "uri",
                                "ref": "${<name>.uri}",
                                "secret": true,
                                "template": "postgres://${<name>.user}@<name>:5432/brainpod",
                                "description": "Full connection string."
                            }]
                        }]
                    }
                }
            }
        });

        let resources = resource_schemas(&spec).unwrap();
        let [postgres] = resources.as_slice() else {
            panic!("expected one resource");
        };

        assert_eq!(
            postgres.variables.pointer("/0/ref").and_then(Value::as_str),
            Some("${<name>.uri}")
        );
        assert_eq!(
            postgres
                .variables
                .pointer("/0/secret")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert!(postgres.schema.get("x-brainpod-variables").is_none());
    }

    #[test]
    fn reports_an_empty_catalog_for_kinds_without_variables() {
        let spec = json!({
            "components": {
                "schemas": {
                    "ResourceInput": {
                        "oneOf": [{"properties": {"kind": {"const": "Disk"}}}]
                    }
                }
            }
        });

        let resources = resource_schemas(&spec).unwrap();

        assert_eq!(resources[0].variables, json!([]));
    }
}
