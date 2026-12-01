use std::sync::Arc;

use fabro_types::{RunId, RunStatusKind, StageId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::common::{FabroToolBackend, ToolError, ToolResult};

const MAX_ARTIFACT_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroRunArtifactSearchParams {
    pub workflow:      String,
    pub relative_path: String,
    pub stage_id:      Option<String>,
    pub status:        Option<Vec<String>>,
    pub first:         Option<usize>,
    pub after:         Option<String>,
}

#[derive(Debug)]
pub struct ValidatedArtifactSearch {
    pub workflow:      String,
    pub relative_path: String,
    pub stage_id:      Option<String>,
    pub status:        Vec<RunStatusKind>,
    pub first:         usize,
    pub after:         Option<String>,
}

impl TryFrom<FabroRunArtifactSearchParams> for ValidatedArtifactSearch {
    type Error = ToolError;

    fn try_from(value: FabroRunArtifactSearchParams) -> ToolResult<Self> {
        let workflow = required("workflow", value.workflow)?;
        let relative_path = required("relative_path", value.relative_path)?;
        let stage_id = value
            .stage_id
            .map(|value| required("stage_id", value))
            .transpose()?;
        let first = value.first.unwrap_or(20);
        if !(1..=100).contains(&first) {
            return Err(ToolError::message("first must be between 1 and 100"));
        }
        let status = value
            .status
            .unwrap_or_else(|| vec!["succeeded".to_string()])
            .into_iter()
            .map(|status| {
                status
                    .parse::<RunStatusKind>()
                    .map_err(|_| ToolError::message(format!("unknown run status `{status}`")))
            })
            .collect::<ToolResult<Vec<_>>>()?;
        if status.is_empty() {
            return Err(ToolError::message("status must not be empty"));
        }
        Ok(Self {
            workflow,
            relative_path,
            stage_id,
            status,
            first,
            after: value.after,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct ArtifactSearchEntry {
    pub run_id:        String,
    pub workflow:      String,
    pub completed_at:  Option<String>,
    pub stage_id:      String,
    pub retry:         u32,
    pub relative_path: String,
    pub size:          u64,
    pub sha256:        Option<String>,
    pub digest_state:  &'static str,
}
#[derive(Debug, Serialize)]
pub struct ArtifactSearchSkip {
    pub run_id: String,
    pub reason: String,
}
#[derive(Debug, Serialize)]
pub struct ArtifactSearchResult {
    pub artifacts:         Vec<ArtifactSearchEntry>,
    pub skipped_producers: Vec<ArtifactSearchSkip>,
    pub next_cursor:       Option<String>,
}

pub async fn run_artifact_search(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedArtifactSearch,
) -> ToolResult<ArtifactSearchResult> {
    let mut runs = backend
        .list_store_runs()
        .await
        .map_err(|error| ToolError::from_anyhow(&error))?;
    runs.retain(|run| {
        run.workflow.name.as_deref() == Some(&params.workflow)
            || run.workflow.graph_name.as_deref() == Some(&params.workflow)
            || run.workflow.slug.as_deref() == Some(&params.workflow)
    });
    runs.sort_by(|left, right| {
        right
            .timestamps
            .completed_at
            .cmp(&left.timestamps.completed_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    if let Some(after) = &params.after {
        if let Some(position) = runs.iter().position(|run| run.id.to_string() == *after) {
            runs = runs.into_iter().skip(position + 1).collect();
        }
    }
    let mut artifacts = Vec::new();
    let mut skipped_producers = Vec::new();
    let mut last_run = None;
    let has_more_runs = runs.len() > 100;
    for run in runs.into_iter().take(100) {
        last_run = Some(run.id.to_string());
        if run.lifecycle.archived || !params.status.contains(&run.lifecycle.status.kind()) {
            skipped_producers.push(ArtifactSearchSkip {
                run_id: run.id.to_string(),
                reason: if run.lifecycle.archived {
                    "producer is archived".to_string()
                } else {
                    format!(
                        "producer status {} is ineligible",
                        run.lifecycle.status.kind()
                    )
                },
            });
            continue;
        }
        match backend.list_run_artifacts(&run.id).await {
            Ok(entries) => {
                for entry in entries {
                    if entry.relative_path == params.relative_path
                        && params
                            .stage_id
                            .as_deref()
                            .is_none_or(|stage| stage == entry.stage_id)
                    {
                        let stage_id: StageId = entry.stage_id.parse().map_err(|error| {
                            ToolError::message(format!(
                                "server returned invalid artifact stage_id: {error}"
                            ))
                        })?;
                        let retry = entry.retry.cast_unsigned();
                        let size = entry.size.cast_unsigned();
                        if usize::try_from(size).map_or(true, |size| size > MAX_ARTIFACT_BYTES) {
                            skipped_producers.push(ArtifactSearchSkip {
                                run_id: run.id.to_string(),
                                reason: "artifact exceeds the 10 MiB read limit".to_string(),
                            });
                            continue;
                        }
                        let bytes = match backend
                            .download_run_artifact(&run.id, &stage_id, retry, &entry.relative_path)
                            .await
                        {
                            Ok(bytes)
                                if bytes.len() == usize::try_from(size).unwrap_or(usize::MAX) =>
                            {
                                bytes
                            }
                            Ok(_) => {
                                skipped_producers.push(ArtifactSearchSkip {
                                    run_id: run.id.to_string(),
                                    reason: "artifact length differs from its metadata".to_string(),
                                });
                                continue;
                            }
                            Err(error) => {
                                skipped_producers.push(ArtifactSearchSkip {
                                    run_id: run.id.to_string(),
                                    reason: format!("artifact unavailable: {error}"),
                                });
                                continue;
                            }
                        };
                        artifacts.push(ArtifactSearchEntry {
                            run_id: run.id.to_string(),
                            workflow: params.workflow.clone(),
                            completed_at: run.timestamps.completed_at.map(|time| time.to_rfc3339()),
                            stage_id: entry.stage_id,
                            retry,
                            relative_path: entry.relative_path,
                            size,
                            sha256: Some(hex::encode(Sha256::digest(&bytes))),
                            digest_state: "verified",
                        });
                        if artifacts.len() == params.first {
                            break;
                        }
                    }
                }
            }
            Err(error) => skipped_producers.push(ArtifactSearchSkip {
                run_id: run.id.to_string(),
                reason: error.to_string(),
            }),
        }
        if artifacts.len() == params.first {
            break;
        }
    }
    let next_cursor = (has_more_runs || artifacts.len() == params.first)
        .then_some(last_run)
        .flatten();
    Ok(ArtifactSearchResult {
        artifacts,
        skipped_producers,
        next_cursor,
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroRunArtifactGetParams {
    pub run_id:          String,
    pub stage_id:        String,
    pub retry:           u32,
    pub relative_path:   String,
    pub expected_sha256: String,
}
#[derive(Debug)]
pub struct ValidatedArtifactGet {
    pub run_id:          RunId,
    pub stage_id:        StageId,
    pub retry:           u32,
    pub relative_path:   String,
    pub expected_sha256: String,
}
impl TryFrom<FabroRunArtifactGetParams> for ValidatedArtifactGet {
    type Error = ToolError;
    fn try_from(value: FabroRunArtifactGetParams) -> ToolResult<Self> {
        let run_id = required("run_id", value.run_id).and_then(|value| {
            value
                .parse()
                .map_err(|error| ToolError::message(format!("invalid run_id: {error}")))
        })?;
        let stage_id = required("stage_id", value.stage_id).and_then(|value| {
            value
                .parse()
                .map_err(|error| ToolError::message(format!("invalid stage_id: {error}")))
        })?;
        let expected_sha256 = required("expected_sha256", value.expected_sha256)?;
        if expected_sha256.len() != 64
            || !expected_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(ToolError::message(
                "expected_sha256 must be a lowercase 64-character SHA-256 digest",
            ));
        }
        Ok(Self {
            run_id,
            stage_id,
            retry: value.retry,
            relative_path: required("relative_path", value.relative_path)?,
            expected_sha256,
        })
    }
}
#[derive(Debug, Serialize)]
pub struct ArtifactGetResult {
    pub run_id:        String,
    pub stage_id:      String,
    pub retry:         u32,
    pub relative_path: String,
    pub byte_length:   usize,
    pub sha256:        String,
    pub text:          Option<String>,
}
pub async fn get_run_artifact(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedArtifactGet,
    include_text: bool,
) -> ToolResult<(ArtifactGetResult, Vec<u8>)> {
    let bytes = backend
        .download_run_artifact(
            &params.run_id,
            &params.stage_id,
            params.retry,
            &params.relative_path,
        )
        .await
        .map_err(|error| ToolError::from_anyhow(&error))?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(ToolError::message("artifact exceeds the 10 MiB read limit"));
    }
    let sha256 = hex::encode(Sha256::digest(&bytes));
    if sha256 != params.expected_sha256 {
        return Err(ToolError::message(
            "artifact SHA-256 does not match expected_sha256",
        ));
    }
    let text = if include_text {
        Some(
            String::from_utf8(bytes.clone())
                .map_err(|_| ToolError::message("binary artifacts require native output_path"))?,
        )
    } else {
        None
    };
    Ok((
        ArtifactGetResult {
            run_id: params.run_id.to_string(),
            stage_id: params.stage_id.to_string(),
            retry: params.retry,
            relative_path: params.relative_path,
            byte_length: bytes.len(),
            sha256,
            text,
        },
        bytes,
    ))
}
pub fn run_artifact_search_text(result: &ArtifactSearchResult) -> String {
    format!(
        "found {} matching Fabro artifact(s)",
        result.artifacts.len()
    )
}
pub fn run_artifact_get_text(result: &ArtifactGetResult) -> String {
    format!(
        "verified Fabro artifact {} ({} bytes)",
        result.relative_path, result.byte_length
    )
}
fn required(name: &str, value: String) -> ToolResult<String> {
    let value = value.trim().to_string();
    (!value.is_empty())
        .then_some(value)
        .ok_or_else(|| ToolError::message(format!("{name} is required")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_get_requires_a_canonical_sha256() {
        let error = ValidatedArtifactGet::try_from(FabroRunArtifactGetParams {
            run_id:          "01KRBZW5C00000000000000001".to_string(),
            stage_id:        "build@1".to_string(),
            retry:           1,
            relative_path:   "checkpoint.json".to_string(),
            expected_sha256: "ABC".to_string(),
        })
        .expect_err("short uppercase hash must be rejected");

        assert_eq!(
            error.as_str(),
            "expected_sha256 must be a lowercase 64-character SHA-256 digest"
        );
    }

    #[test]
    fn artifact_search_defaults_to_successful_producers() {
        let validated = ValidatedArtifactSearch::try_from(FabroRunArtifactSearchParams {
            workflow:      "maintenance".to_string(),
            relative_path: "checkpoint.json".to_string(),
            stage_id:      None,
            status:        None,
            first:         None,
            after:         None,
        })
        .expect("valid search");

        assert_eq!(validated.status, vec![RunStatusKind::Succeeded]);
        assert_eq!(validated.first, 20);
    }
}
