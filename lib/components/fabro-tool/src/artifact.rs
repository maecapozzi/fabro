use std::sync::Arc;

use fabro_types::{RunId, RunStatusKind, StageId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::common::{FabroToolBackend, ToolError, ToolResult};

/// Maximum artifact size accepted by the native read-only artifact tools.
pub const MAX_ARTIFACT_BYTES: usize = 10 * 1024 * 1024;
const MAX_INLINE_ARTIFACT_TEXT_BYTES: usize = 256 * 1024;
const MAX_SCANNED_PRODUCERS: usize = 100;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FabroRunArtifactSearchParams {
    /// Exact registered producer workflow slug (not its optional display name).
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

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ArtifactSearchCursor {
    query_sha256: String,
    run_id:       String,
    entry:        Option<ArtifactCursorEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ArtifactCursorEntry {
    stage_id:      String,
    retry:         u32,
    relative_path: String,
}

impl ArtifactSearchCursor {
    fn decode(after: &str, query_sha256: &str) -> ToolResult<Self> {
        let bytes = hex::decode(after)
            .map_err(|_| ToolError::message("after must be a valid artifact search cursor"))?;
        let cursor = serde_json::from_slice::<Self>(&bytes)
            .map_err(|_| ToolError::message("after must be a valid artifact search cursor"))?;
        if cursor.query_sha256 != query_sha256 {
            return Err(ToolError::message(
                "after does not match the artifact search query",
            ));
        }
        Ok(cursor)
    }

    fn encode(&self) -> ToolResult<String> {
        serde_json::to_vec(self).map(hex::encode).map_err(|error| {
            ToolError::message(format!("failed to encode artifact cursor: {error}"))
        })
    }
}

pub async fn run_artifact_search(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedArtifactSearch,
) -> ToolResult<ArtifactSearchResult> {
    let mut runs = backend
        .list_store_runs()
        .await
        .map_err(|error| ToolError::from_anyhow(&error))?;
    runs.retain(|run| run.workflow.slug.as_deref() == Some(&params.workflow));
    runs.sort_by(|left, right| {
        right
            .timestamps
            .completed_at
            .cmp(&left.timestamps.completed_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    let query_sha256 = search_query_sha256(&params)?;
    let after = params
        .after
        .as_deref()
        .map(|after| ArtifactSearchCursor::decode(after, &query_sha256))
        .transpose()?;
    if let Some(after) = &after {
        let Some(position) = runs
            .iter()
            .position(|run| run.id.to_string() == after.run_id)
        else {
            return Err(ToolError::message(
                "after refers to a producer outside this artifact search",
            ));
        };
        let skip = usize::from(after.entry.is_none());
        runs = runs.into_iter().skip(position + skip).collect();
    }
    let mut artifacts = Vec::new();
    let mut skipped_producers = Vec::new();
    let mut next_cursor = None;
    let mut last_completed_run = None;
    let mut last_artifact_cursor = None;
    for (inspected, run) in runs.into_iter().enumerate() {
        if inspected == MAX_SCANNED_PRODUCERS {
            next_cursor = if artifacts.len() == params.first {
                last_artifact_cursor.clone()
            } else {
                last_completed_run.map(|run_id| ArtifactSearchCursor {
                    query_sha256: query_sha256.clone(),
                    run_id,
                    entry: None,
                })
            };
            break;
        }
        if !params.status.contains(&run.lifecycle.status.kind()) {
            skipped_producers.push(ArtifactSearchSkip {
                run_id: run.id.to_string(),
                reason: format!(
                    "producer status {} is ineligible",
                    run.lifecycle.status.kind()
                ),
            });
            last_completed_run = Some(run.id.to_string());
            continue;
        }
        match backend.list_run_artifacts(&run.id).await {
            Ok(entries) => {
                let mut entries = entries
                    .into_iter()
                    .filter(|entry| {
                        entry.relative_path == params.relative_path
                            && params
                                .stage_id
                                .as_deref()
                                .is_none_or(|stage| stage == entry.stage_id)
                    })
                    .collect::<Vec<_>>();
                entries.sort_by(|left, right| {
                    (&left.stage_id, left.retry, &left.relative_path).cmp(&(
                        &right.stage_id,
                        right.retry,
                        &right.relative_path,
                    ))
                });
                if let Some(last) = after
                    .as_ref()
                    .filter(|cursor| cursor.run_id == run.id.to_string())
                    .and_then(|cursor| cursor.entry.as_ref())
                {
                    if !entries.iter().any(|entry| {
                        entry.stage_id == last.stage_id
                            && entry.retry.cast_unsigned() == last.retry
                            && entry.relative_path == last.relative_path
                    }) {
                        return Err(ToolError::message(
                            "after refers to an artifact outside this search",
                        ));
                    }
                }
                for entry in entries {
                    if after.as_ref().is_some_and(|cursor| {
                        cursor.run_id == run.id.to_string()
                            && cursor.entry.as_ref().is_some_and(|last| {
                                (
                                    &entry.stage_id,
                                    entry.retry.cast_unsigned(),
                                    &entry.relative_path,
                                ) <= (&last.stage_id, last.retry, &last.relative_path)
                            })
                    }) {
                        continue;
                    }
                    let retry = entry.retry.cast_unsigned();
                    let size = entry.size.cast_unsigned();
                    let Some(sha256) = entry.sha256 else {
                        skipped_producers.push(ArtifactSearchSkip {
                            run_id: run.id.to_string(),
                            reason: "artifact has no immutable collected digest".to_string(),
                        });
                        continue;
                    };
                    if usize::try_from(size).map_or(true, |size| size > MAX_ARTIFACT_BYTES) {
                        skipped_producers.push(ArtifactSearchSkip {
                            run_id: run.id.to_string(),
                            reason: "artifact exceeds the 10 MiB read limit".to_string(),
                        });
                        continue;
                    }
                    if artifacts.len() == params.first {
                        next_cursor = last_artifact_cursor.clone();
                        break;
                    }
                    artifacts.push(ArtifactSearchEntry {
                        run_id: run.id.to_string(),
                        workflow: params.workflow.clone(),
                        completed_at: run.timestamps.completed_at.map(|time| time.to_rfc3339()),
                        stage_id: entry.stage_id.clone(),
                        retry,
                        relative_path: entry.relative_path.clone(),
                        size,
                        sha256: Some(sha256.clone()),
                        digest_state: "collected",
                    });
                    last_artifact_cursor = Some(ArtifactSearchCursor {
                        query_sha256: query_sha256.clone(),
                        run_id:       run.id.to_string(),
                        entry:        Some(ArtifactCursorEntry {
                            stage_id: entry.stage_id,
                            retry,
                            relative_path: entry.relative_path,
                        }),
                    });
                }
            }
            Err(error) => skipped_producers.push(ArtifactSearchSkip {
                run_id: run.id.to_string(),
                reason: error.to_string(),
            }),
        }
        if next_cursor.is_some() {
            break;
        }
        last_completed_run = Some(run.id.to_string());
    }
    Ok(ArtifactSearchResult {
        artifacts,
        skipped_producers,
        next_cursor: next_cursor.map(|cursor| cursor.encode()).transpose()?,
    })
}

fn search_query_sha256(params: &ValidatedArtifactSearch) -> ToolResult<String> {
    serde_json::to_vec(&(
        &params.workflow,
        &params.relative_path,
        &params.stage_id,
        &params.status,
    ))
    .map(|query| hex::encode(Sha256::digest(query)))
    .map_err(|error| ToolError::message(format!("failed to encode artifact search query: {error}")))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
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
    let entries = backend
        .list_run_artifacts(&params.run_id)
        .await
        .map_err(|error| ToolError::from_anyhow(&error))?;
    let matching = entries
        .into_iter()
        .filter(|entry| {
            entry.stage_id == params.stage_id.to_string()
                && entry.retry.cast_unsigned() == params.retry
                && entry.relative_path == params.relative_path
        })
        .collect::<Vec<_>>();
    let [entry] = matching.as_slice() else {
        return Err(ToolError::message(if matching.is_empty() {
            "artifact selector did not match an immutable collected artifact"
        } else {
            "artifact selector is ambiguous"
        }));
    };
    let size = entry.size.cast_unsigned();
    if usize::try_from(size).map_or(true, |size| size > MAX_ARTIFACT_BYTES) {
        return Err(ToolError::message("artifact exceeds the 10 MiB read limit"));
    }
    let Some(metadata_sha256) = entry.sha256.as_deref() else {
        return Err(ToolError::message(
            "artifact selector has no immutable collected digest",
        ));
    };
    if metadata_sha256 != params.expected_sha256.as_str() {
        return Err(ToolError::message(
            "artifact SHA-256 does not match expected_sha256",
        ));
    }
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
    if bytes.len() != usize::try_from(size).unwrap_or(usize::MAX) {
        return Err(ToolError::message(
            "artifact length differs from immutable metadata",
        ));
    }
    let sha256 = hex::encode(Sha256::digest(&bytes));
    if sha256 != params.expected_sha256 {
        return Err(ToolError::message(
            "artifact SHA-256 does not match expected_sha256",
        ));
    }
    let text = if include_text {
        if bytes.len() > MAX_INLINE_ARTIFACT_TEXT_BYTES {
            return Err(ToolError::message(
                "artifact exceeds the 256 KiB inline text limit; use native output_path",
            ));
        }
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
    let trimmed_len = value.trim().len();
    if trimmed_len == 0 {
        return Err(ToolError::message(format!("{name} is required")));
    }
    if trimmed_len == value.len() {
        Ok(value)
    } else {
        Ok(value.trim().to_owned())
    }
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
    fn external_artifact_get_params_reject_native_output_path() {
        let error = serde_json::from_value::<FabroRunArtifactGetParams>(serde_json::json!({
            "run_id": "01KRBZW5C00000000000000001",
            "stage_id": "build@1",
            "retry": 1,
            "relative_path": "checkpoint.json",
            "expected_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "output_path": "restored/checkpoint.json",
        }))
        .expect_err("output_path belongs to native run-tool plumbing, not external MCP");

        assert!(error.to_string().contains("output_path"));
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

    #[test]
    fn artifact_search_cursor_is_bound_to_its_query() {
        let params = ValidatedArtifactSearch {
            workflow:      "maintenance".to_string(),
            relative_path: "checkpoint.json".to_string(),
            stage_id:      Some("PRMaintenance@1".to_string()),
            status:        vec![RunStatusKind::Succeeded],
            first:         1,
            after:         None,
        };
        let query = search_query_sha256(&params).expect("query hash");
        let cursor = ArtifactSearchCursor {
            query_sha256: query.clone(),
            run_id:       "01KRBZW5C00000000000000001".to_string(),
            entry:        Some(ArtifactCursorEntry {
                stage_id:      "PRMaintenance@1".to_string(),
                retry:         1,
                relative_path: "checkpoint.json".to_string(),
            }),
        }
        .encode()
        .expect("cursor encoding");

        assert!(ArtifactSearchCursor::decode(&cursor, &query).is_ok());
        let error =
            ArtifactSearchCursor::decode(&cursor, "different query").expect_err("query mismatch");
        assert_eq!(
            error.as_str(),
            "after does not match the artifact search query"
        );
    }

    #[test]
    fn artifact_search_rejects_malformed_cursor() {
        let error = ArtifactSearchCursor::decode("not-hex", "query").expect_err("malformed cursor");
        assert_eq!(
            error.as_str(),
            "after must be a valid artifact search cursor"
        );
    }
}
