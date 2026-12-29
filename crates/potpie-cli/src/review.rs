//! A read-only brief for the committed changes on the current Git branch.

use std::path::Path;

use clap::Args;
use potpie_core::protocol::requests::ResolveRequest;
use potpie_core::protocol::results::AgentEnvelope;
use potpie_core::protocol::{OperationResult, Payload};
use potpie_core::repository::{is_local_path, RepositoryIdentity};
use potpie_core::scope::CodeScope;
use serde::Serialize;
use serde_json::{json, Value};

use crate::answer::Answer;
use crate::client::{wrong_answer, ClientError};
use crate::documents::{git, git_bytes};
use crate::hosts::Origin;
use crate::session::{public_remote, working_folder, Session};

const MAX_FILES: usize = 64;
const MAX_RESULTS: i64 = 100;

#[derive(Debug, Args)]
pub struct ReviewArgs {
    /// Compare the merge base of this ref and HEAD with HEAD.
    #[arg(long)]
    base: String,
    /// Maximum number of findings to show.
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(i64).range(1..=MAX_RESULTS))]
    limit: i64,
}

#[derive(Serialize)]
struct ChangedFile<'a> {
    status: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_path: Option<&'a str>,
}

#[derive(Serialize)]
struct Finding {
    claim_key: String,
    family: String,
    summary: String,
    source_refs: Vec<String>,
    matched_paths: Vec<String>,
}

pub async fn run(session: &Session, args: ReviewArgs) -> Result<Answer, ClientError> {
    let root = git(&working_folder()?, &["rev-parse", "--show-toplevel"])
        .await
        .ok_or_else(|| {
            ClientError::validation("git_checkout_required", "Could not locate a Git checkout.")
                .next("run this command in a Git worktree with Git installed")
        })?;
    let folder = Path::new(&root);
    let base_ref = commit(folder, &args.base).await?;
    let head = commit(folder, "HEAD").await?;
    let base = git(folder, &["merge-base", &base_ref, &head])
        .await
        .ok_or_else(|| {
            ClientError::validation(
                "git_merge_base_missing",
                "Could not find a common Git commit.",
            )
            .next("check the base ref and fetch its history if the checkout is shallow")
        })?;
    let changes = git_bytes(
        folder,
        &[
            "diff",
            "--name-status",
            "-z",
            "--find-renames",
            "--no-relative",
            "--no-ext-diff",
            "--no-textconv",
            &base,
            &head,
            "--",
        ],
    )
    .await
    .ok_or_else(|| {
        ClientError::unavailable("git_diff_failed", "Could not read the Git diff.", None)
    })?;
    let mut files = changed_files(&changes)?;
    files.sort_unstable_by(|left, right| left.path.cmp(right.path));
    let omitted_files = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);
    let mut paths: Vec<_> = files
        .iter()
        .flat_map(|file| file.previous_path.into_iter().chain([file.path]))
        .collect();
    paths.sort_unstable();
    paths.dedup();

    let mut findings = Vec::new();
    let mut pot_id = None;
    let mut more_results = false;
    if !paths.is_empty() {
        let location = git(folder, &["remote", "get-url", "origin"])
            .await
            .as_deref()
            .and_then(public_remote)
            .filter(|remote| !remote.is_empty())
            .unwrap_or_else(|| {
                folder
                    .canonicalize()
                    .unwrap_or_else(|_| folder.to_path_buf())
                    .display()
                    .to_string()
            });
        if session.origin == Origin::Managed && is_local_path(&location) {
            return Err(ClientError::validation(
                "repo_unresolved",
                "A review on a managed host needs a Git origin for the checkout.",
            ));
        }
        let repo = RepositoryIdentity::parse(&location).ok_or_else(|| {
            ClientError::validation("repo_unresolved", "Could not identify this Git repository.")
        })?;
        let request = ResolveRequest {
            intent: Some("review".into()),
            include: vec!["decisions".into(), "prior_bugs".into()],
            scope: [
                ("repo".into(), json!(location)),
                ("paths".into(), json!(paths)),
            ]
            .into_iter()
            .collect(),
            max_items: MAX_RESULTS,
            code: Some(false),
            ..ResolveRequest::default()
        };
        let OperationResult::Resolve(result) = session.run(Payload::Resolve(request)).await? else {
            return Err(wrong_answer());
        };
        more_results = result.metadata.get("more_results_available") == Some(&Value::Bool(true));
        findings = findings_for_diff(&repo, &paths, &result);
        pot_id = Some(result.pot_id);
    }
    let limit = args.limit as usize;
    more_results |= findings.len() > limit;
    findings.truncate(limit);
    let shown = show(&files, &findings, omitted_files, more_results);
    let mut answer = Answer::from(json!({
        "base": base,
        "head": head,
        "pot_id": pot_id,
        "changed_files": files,
        "omitted_files": omitted_files,
        "items": findings,
        "more_results_available": more_results,
    }));
    answer.shown = Some(shown.into());
    Ok(answer)
}

async fn commit(folder: &Path, reference: &str) -> Result<String, ClientError> {
    let revision = format!("{reference}^{{commit}}");
    git(
        folder,
        &["rev-parse", "--verify", "--end-of-options", &revision],
    )
    .await
    .ok_or_else(|| {
        ClientError::validation(
            "git_ref_unresolved",
            format!(
                "Could not resolve Git ref {} to a commit.",
                reference.escape_debug()
            ),
        )
    })
}

fn changed_files(bytes: &[u8]) -> Result<Vec<ChangedFile<'_>>, ClientError> {
    let malformed = || {
        ClientError::unavailable(
            "git_diff_unreadable",
            "Could not read the file names in the Git diff as UTF-8.",
            None,
        )
    };
    let mut fields = std::str::from_utf8(bytes)
        .map_err(|_| malformed())?
        .split_terminator('\0');
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let first = fields
            .next()
            .filter(|path| !path.is_empty())
            .ok_or_else(malformed)?;
        let (path, previous_path) = if status.starts_with(['R', 'C']) {
            let second = fields
                .next()
                .filter(|path| !path.is_empty())
                .ok_or_else(malformed)?;
            (second, Some(first))
        } else {
            (first, None)
        };
        files.push(ChangedFile {
            status,
            path,
            previous_path,
        });
    }
    Ok(files)
}

fn findings_for_diff(
    repo: &RepositoryIdentity,
    paths: &[&str],
    result: &AgentEnvelope,
) -> Vec<Finding> {
    let mut findings: Vec<_> = result
        .items
        .iter()
        .filter(|item| matches!(item.include.as_str(), "decisions" | "prior_bugs"))
        .filter_map(|item| {
            let text = |key| item.payload.get(key).and_then(Value::as_str);
            let properties = item.payload.get("properties");
            let scope = CodeScope::from_claim_parts(
                &result.pot_id,
                [
                    text("subject_key").unwrap_or_default(),
                    text("object_key").unwrap_or_default(),
                ],
                text("environment"),
                properties.and_then(|p| p.get("code_scope")),
            );
            if !scope.names_repository(repo) {
                return None;
            }
            let matched_paths: Vec<_> = paths
                .iter()
                .copied()
                .filter(|p| scope.covers_file(p))
                .map(str::to_owned)
                .collect();
            if matched_paths.is_empty() && !scope.is_repository_wide() {
                return None;
            }
            let source_refs = item
                .payload
                .get("source_refs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            Some(Finding {
                claim_key: item.candidate_key.clone(),
                family: item.include.clone(),
                summary: text("fact")
                    .filter(|one| !one.is_empty())
                    .or_else(|| text("description"))
                    .unwrap_or(&item.candidate_key)
                    .to_owned(),
                source_refs,
                matched_paths,
            })
        })
        .collect();
    // The reader already deduplicates claim keys. Keep its ranking within each group.
    findings.sort_by_key(|finding| finding.matched_paths.is_empty());
    findings
}

fn show(
    files: &[ChangedFile<'_>],
    findings: &[Finding],
    omitted_files: usize,
    more_results: bool,
) -> String {
    if files.is_empty() {
        return "No committed changes in this Git diff.".into();
    }
    let mut lines = vec!["Changed files".to_owned()];
    for file in files {
        let previous = file
            .previous_path
            .map(|path| format!("{} -> ", path.escape_debug()))
            .unwrap_or_default();
        lines.push(format!(
            "  {}  {previous}{}",
            file.status,
            file.path.escape_debug()
        ));
    }
    if omitted_files > 0 {
        lines.push(format!("  {omitted_files} more files omitted"));
    }
    if findings.is_empty() {
        lines.push("No recorded decisions or past bugs matched the files reviewed.".into());
    }
    for item in findings {
        let place = if item.matched_paths.is_empty() {
            "repository-wide".to_owned()
        } else {
            item.matched_paths
                .iter()
                .map(|p| p.escape_debug().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let label = if item.family == "decisions" {
            "Decision"
        } else {
            "Past bug"
        };
        let summary = item
            .summary
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("[{label}] {} ({place})", summary.escape_debug()));
        for source in &item.source_refs {
            lines.push(format!("  {}", source.escape_debug()));
        }
    }
    if more_results {
        lines.push("The result limit was reached. This brief may omit evidence.".into());
    }
    lines.join("\n")
}
