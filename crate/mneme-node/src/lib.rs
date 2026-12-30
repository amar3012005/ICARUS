//! mneme Node.js binding (napi-rs). Exposes the `.amr` engine as a drop-in vector store so
//! HIVEMIND's `indexer.js` can call it in place of Qdrant. Methods are synchronous over a
//! per-org shard held in the JS object; the JS wrapper (MnemeVectorStore) adapts them to the
//! async `upsert`/`search` interface HIVEMIND expects.

pub mod vault;

use icarus_harness as harness;
use icarus_ledger::{
    Anchor, AnchorStatus, EnvSigner, KeyLocation, RecordSigner, SignedShard, SlotStatus,
};
use mneme_bm25::{bm25_search, Bm25Doc, Bm25Params};
use mseg::{Filter, MemoryInput};
use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

/// Extract the record id from a stored JSON payload without a full JSON parse: the agent always
/// serializes `{"id":"<uuid>",...}` (or with the id elsewhere in the object) — find `"id":"` and
/// read to the closing quote. Cheap enough to run over every slot at open().
fn extract_id(text: &str) -> Option<&str> {
    let start = text.find("\"id\":\"")? + 6;
    let rest = &text[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn hash_id(id: &str) -> u64 {
    let mut h = DefaultHasher::new();
    id.hash(&mut h);
    h.finish()
}

fn harness_json(value: serde_json::Value) -> Result<String> {
    serde_json::to_string(&value).map_err(|error| Error::from_reason(error.to_string()))
}

/// Largest JSON document a native harness binding parses: a bigger one is refused before any parse.
const MAX_JSON_INPUT_BYTES: usize = 8 * 1024 * 1024;

fn check_json_input(json: &str, what: &str) -> Result<()> {
    if json.len() > MAX_JSON_INPUT_BYTES {
        return Err(Error::from_reason(format!(
            "{what} is larger than {MAX_JSON_INPUT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Rust-backed ICARUS Harness bridge. The JavaScript CLI/TUI layer transports these values but
/// never owns the persistent policy, task, lock, or event semantics.
#[napi]
pub fn harness_init(repo_root: String, agents: Vec<String>) -> Result<String> {
    let result = harness::init(
        std::path::Path::new(&repo_root),
        harness::InitOptions { agents },
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::json!({
        "created": result.created,
        "manifest": result.manifest,
        "graph_migrated": result.graph_migrated,
    }))
}

#[napi]
pub fn harness_migrate(repo_root: String, dry_run: bool, agents: Vec<String>) -> Result<String> {
    let report = harness::migrate(
        std::path::Path::new(&repo_root),
        dry_run,
        harness::InitOptions { agents },
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(report).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_doctor(repo_root: String) -> Result<String> {
    let report = harness::doctor(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::json!({
        "healthy": report.healthy,
        "repo_id": report.repo_id,
        "checks": report.checks.into_iter().map(|check| serde_json::json!({"id": check.id, "status": check.status, "detail": check.detail})).collect::<Vec<_>>(),
        "issues": report.issues,
    }))
}

#[napi]
pub fn harness_doctor_task(
    repo_root: String,
    task_id: String,
    rebind_path: Option<String>,
    expected_branch: Option<String>,
) -> Result<String> {
    let report = harness::doctor_task(
        std::path::Path::new(&repo_root),
        &task_id,
        rebind_path.map(std::path::PathBuf::from),
        expected_branch,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::json!({
        "healthy": report.healthy,
        "task_id": report.task_id,
        "status": report.status,
        "workspace": report.workspace,
        "checks": report.checks.into_iter().map(|check| serde_json::json!({"id": check.id, "status": check.status, "detail": check.detail})).collect::<Vec<_>>(),
        "issues": report.issues,
        "repairs": report.repairs,
    }))
}

/// Read and validate the repository policy in the Rust authority. The Node CLI/MCP layer may
/// display the result, but cannot parse YAML or decide whether an invalid policy is acceptable.
#[napi]
pub fn harness_policy_check(repo_root: String) -> Result<String> {
    let policy = harness::load_repository_policy(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(policy).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Rust-derived repository identity for an optional authority transport.  Node never derives a
/// repo id from a mutable path or remote URL itself.
#[napi]
pub fn harness_repository_identity(repo_root: String) -> Result<String> {
    let manifest = harness::repository_identity(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(manifest).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Read a durable Rust-recorded policy denial by id. The Node layer does not recreate policy
/// reasons from current files, because current policy can differ from the decision-time state.
#[napi]
pub fn harness_policy_explain(repo_root: String, denial_id: String) -> Result<String> {
    let denial = harness::explain_policy_denial(std::path::Path::new(&repo_root), &denial_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(denial).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_start_task(
    repo_root: String,
    objective: String,
    contract_json: String,
    workspace_path: Option<String>,
    expected_branch: Option<String>,
) -> Result<String> {
    check_json_input(&contract_json, "task contract JSON")?;
    let contract = serde_json::from_str(&contract_json)
        .map_err(|error| Error::from_reason(format!("invalid task contract JSON: {error}")))?;
    let task = harness::start_task_in_worktree(
        std::path::Path::new(&repo_root),
        objective,
        contract,
        workspace_path.map(std::path::PathBuf::from),
        expected_branch,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::to_value(task).map_err(|error| Error::from_reason(error.to_string()))?)
}

#[napi]
pub fn harness_task_status(repo_root: String, task_id: String) -> Result<String> {
    let task = harness::task_status(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::to_value(task).map_err(|error| Error::from_reason(error.to_string()))?)
}

#[napi]
pub fn harness_start_release_candidate_dogfood(
    repo_root: String,
    release_id: String,
) -> Result<String> {
    let dogfood =
        harness::start_release_candidate_dogfood(std::path::Path::new(&repo_root), &release_id)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(dogfood).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_release_candidate_dogfood_report(repo_root: String) -> Result<String> {
    let report = harness::release_candidate_dogfood_report(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(report).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_attest_release_candidate_dogfood(
    repo_root: String,
    approval_id: String,
    approver: String,
) -> Result<String> {
    let dogfood = harness::attest_release_candidate_dogfood(
        std::path::Path::new(&repo_root),
        &approval_id,
        &approver,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(dogfood).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_transition_task(
    repo_root: String,
    task_id: String,
    target: String,
) -> Result<String> {
    let task = harness::transition_task(std::path::Path::new(&repo_root), &task_id, &target)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::to_value(task).map_err(|error| Error::from_reason(error.to_string()))?)
}

#[napi]
pub fn harness_resume_task(repo_root: String, task_id: String) -> Result<String> {
    let task = harness::resume_task(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::to_value(task).map_err(|error| Error::from_reason(error.to_string()))?)
}

#[napi]
pub fn harness_prepare_run(
    repo_root: String,
    task_id: String,
    agent: String,
    workspace_mode: String,
    acknowledge_dirty_current: bool,
) -> Result<String> {
    let preparation = harness::prepare_run(
        std::path::Path::new(&repo_root),
        &task_id,
        agent,
        workspace_mode,
        acknowledge_dirty_current,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(preparation).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_reconcile_run(repo_root: String, task_id: String) -> Result<String> {
    let result = harness::reconcile_run(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(result).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_validate_agent_arguments(agent: String, arguments_json: String) -> Result<()> {
    check_json_input(&arguments_json, "agent argument list")?;
    let arguments: Vec<String> = serde_json::from_str(&arguments_json)
        .map_err(|error| Error::from_reason(format!("invalid agent argument list: {error}")))?;
    harness::validate_agent_arguments(&agent, &arguments)
        .map_err(|error| Error::from_reason(error.to_string()))
}

#[napi]
pub fn harness_verify_task_criterion(
    repo_root: String,
    task_id: String,
    criterion_id: String,
) -> Result<String> {
    let receipt =
        harness::verify_task_criterion(std::path::Path::new(&repo_root), &task_id, &criterion_id)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_attest_task_criterion(
    repo_root: String,
    task_id: String,
    criterion_id: String,
    approval_id: String,
    approver: String,
    expires_at: Option<String>,
) -> Result<String> {
    let receipt = harness::attest_task_criterion(
        std::path::Path::new(&repo_root),
        &task_id,
        &criterion_id,
        &approval_id,
        &approver,
        expires_at,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_seal_task(repo_root: String, task_id: String) -> Result<String> {
    let result = harness::seal_task(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(result).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_export_task(repo_root: String, task_id: String, redacted: bool) -> Result<String> {
    let receipt = harness::export_task(std::path::Path::new(&repo_root), &task_id, redacted)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Install a transport-authenticated authority snapshot.  JavaScript only carries the opaque
/// JSON document; Rust validates repository identity, scope, expiry, and digest before caching.
#[napi]
pub fn harness_install_authority_snapshot(
    repo_root: String,
    snapshot_json: String,
) -> Result<String> {
    check_json_input(&snapshot_json, "authority snapshot JSON")?;
    let snapshot =
        harness::install_authority_snapshot(std::path::Path::new(&repo_root), &snapshot_json)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(snapshot).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_install_authority_snapshot_with_replacement(
    repo_root: String,
    snapshot_json: String,
    accept_replacement: bool,
) -> Result<String> {
    check_json_input(&snapshot_json, "authority snapshot JSON")?;
    let snapshot = harness::install_authority_snapshot_with_replacement(
        std::path::Path::new(&repo_root),
        &snapshot_json,
        accept_replacement,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(snapshot).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_inspect_authority_sync(repo_root: String) -> Result<String> {
    let inspection = harness::inspect_authority_sync(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(inspection).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Build a redacted outbound bundle.  This method deliberately cannot issue an HTTP request or
/// receive a credential: network transport remains an explicit opt-in adapter boundary.
#[napi]
pub fn harness_build_authority_sync_request(
    repo_root: String,
    task_id: String,
    scope_json: String,
) -> Result<String> {
    check_json_input(&scope_json, "authority scope JSON")?;
    let scope: harness::AuthorityScope = serde_json::from_str(&scope_json)
        .map_err(|error| Error::from_reason(format!("invalid authority scope JSON: {error}")))?;
    let request =
        harness::build_authority_sync_request(std::path::Path::new(&repo_root), &task_id, scope)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(request).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_propose_skill(repo_root: String, skill_json: String) -> Result<String> {
    check_json_input(&skill_json, "harness skill JSON")?;
    let skill = serde_json::from_str(&skill_json)
        .map_err(|error| Error::from_reason(format!("invalid harness skill JSON: {error}")))?;
    let result = harness::propose_skill(std::path::Path::new(&repo_root), skill)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(result).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_evaluate_skill(
    repo_root: String,
    skill_id: String,
    replay_task_id: String,
    baseline_task_id: Option<String>,
) -> Result<String> {
    let evaluation = harness::evaluate_skill(
        std::path::Path::new(&repo_root),
        &skill_id,
        &replay_task_id,
        baseline_task_id.as_deref(),
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(evaluation).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_record_active_skill_outcome(
    repo_root: String,
    skill_id: String,
    task_id: String,
) -> Result<String> {
    let outcome =
        harness::record_active_skill_outcome(std::path::Path::new(&repo_root), &skill_id, &task_id)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(outcome).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_review_active_skills(repo_root: String) -> Result<String> {
    let review = harness::review_active_skills(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(review).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_promote_skill(
    repo_root: String,
    skill_id: String,
    owner_approval: Option<String>,
) -> Result<String> {
    let result =
        harness::promote_skill(std::path::Path::new(&repo_root), &skill_id, owner_approval)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(result).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_retire_skill(
    repo_root: String,
    skill_id: String,
    reason: String,
    owner_approval: Option<String>,
) -> Result<String> {
    let result = harness::retire_skill(
        std::path::Path::new(&repo_root),
        &skill_id,
        &reason,
        owner_approval,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(result).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_amend_task_contract(
    repo_root: String,
    task_id: String,
    contract_json: String,
    reason: String,
    approval_id: Option<String>,
) -> Result<String> {
    check_json_input(&contract_json, "task contract JSON")?;
    let contract = serde_json::from_str(&contract_json)
        .map_err(|error| Error::from_reason(format!("invalid task contract JSON: {error}")))?;
    let task = harness::amend_task_contract(
        std::path::Path::new(&repo_root),
        &task_id,
        contract,
        reason,
        approval_id,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::to_value(task).map_err(|error| Error::from_reason(error.to_string()))?)
}

#[napi]
pub fn harness_checkpoint_task(
    repo_root: String,
    task_id: String,
    phase: String,
    input_json: String,
) -> Result<String> {
    check_json_input(&input_json, "checkpoint input JSON")?;
    let input = serde_json::from_str(&input_json)
        .map_err(|error| Error::from_reason(format!("invalid checkpoint input JSON: {error}")))?;
    let checkpoint =
        harness::checkpoint_task(std::path::Path::new(&repo_root), &task_id, phase, input)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(checkpoint).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_build_context(
    repo_root: String,
    task_id: String,
    budget_tokens: u32,
) -> Result<String> {
    let pack = harness::build_context(
        std::path::Path::new(&repo_root),
        &task_id,
        budget_tokens as usize,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    let markdown = harness::render_context_markdown(&pack);
    harness_json(serde_json::json!({"pack": pack, "markdown": markdown}))
}

#[napi]
pub fn harness_build_context_delta(
    repo_root: String,
    task_id: String,
    checkpoint_sequence: u32,
    budget_tokens: u32,
) -> Result<String> {
    let pack = harness::build_context_delta(
        std::path::Path::new(&repo_root),
        &task_id,
        checkpoint_sequence as u64,
        budget_tokens as usize,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    let markdown = harness::render_context_markdown(&pack);
    harness_json(serde_json::json!({"pack": pack, "markdown": markdown}))
}

#[napi]
pub fn harness_record_graph_receipt(
    repo_root: String,
    source_fingerprint: String,
) -> Result<String> {
    let receipt =
        harness::record_graph_receipt(std::path::Path::new(&repo_root), source_fingerprint)
            .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Return the authoritative graph-source fingerprint. The JavaScript graph adapter uses this
/// rather than maintaining a second hashing implementation, so the fingerprint it stores and
/// the one Rust verifies can never drift because of traversal or ordering differences.
#[napi]
pub fn harness_graph_source_fingerprint(repo_root: String) -> Result<String> {
    let fingerprint = harness::graph_source_fingerprint(std::path::Path::new(&repo_root))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::json!(fingerprint))
}

#[napi]
pub fn harness_skill_authoring_brief(repo_root: String, task_id: String) -> Result<String> {
    let brief = harness::skill_authoring_brief(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(brief).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// A sealed-task learning capture is Rust-derived provenance only. Node deliberately receives no
/// authority to create a lesson or save it until an explicit reviewed draft passes this bridge.
#[napi]
pub fn harness_create_learning_capture(repo_root: String, task_id: String) -> Result<String> {
    let capture = harness::create_learning_capture(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(capture).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_approve_learning_capture(
    repo_root: String,
    capture_id: String,
    capture_digest: String,
    draft_json: String,
) -> Result<String> {
    check_json_input(&draft_json, "learning memory draft JSON")?;
    let draft = serde_json::from_str(&draft_json).map_err(|error| {
        Error::from_reason(format!("invalid learning memory draft JSON: {error}"))
    })?;
    let approval = harness::approve_learning_capture(
        std::path::Path::new(&repo_root),
        &capture_id,
        &capture_digest,
        draft,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(approval).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_record_learning_capture_saved(
    repo_root: String,
    capture_id: String,
    memory_id: String,
    draft_digest: String,
) -> Result<String> {
    let saved = harness::record_learning_capture_saved(
        std::path::Path::new(&repo_root),
        &capture_id,
        &memory_id,
        &draft_digest,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(saved).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

#[napi]
pub fn harness_authorize_action(
    repo_root: String,
    task_id: String,
    kind: String,
    path: Option<String>,
) -> Result<String> {
    let authorization = harness::authorize_action(
        std::path::Path::new(&repo_root),
        &task_id,
        harness::Action { kind, path },
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::json!({"allowed": authorization.allowed, "reason": authorization.reason}),
    )
}

/// Authorize and audit a documented Claude Edit/Write PreToolUse event. The JavaScript hook
/// adapter transports only normalized fields; Rust verifies the prepared execution and appends
/// the resulting allow/deny decision itself.
#[napi]
pub fn harness_authorize_adapter_write(
    repo_root: String,
    task_id: String,
    agent: String,
    tool_name: String,
    path: String,
) -> Result<String> {
    let receipt = harness::authorize_adapter_write(
        std::path::Path::new(&repo_root),
        &task_id,
        &agent,
        &tool_name,
        &path,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Record a typed Claude Edit/Write PostToolUse observation in the Rust audit chain. This is a
/// tool-boundary record only; it cannot substitute for an ICARUS verification receipt.
#[napi]
pub fn harness_record_adapter_post_action(
    repo_root: String,
    task_id: String,
    agent: String,
    tool_name: String,
    path: String,
) -> Result<String> {
    let receipt = harness::record_adapter_post_action(
        std::path::Path::new(&repo_root),
        &task_id,
        &agent,
        &tool_name,
        &path,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Bind the stable thread returned by Codex app-server to a prepared Codex execution. Node may
/// transport the response, but the native harness persists and validates the binding.
#[napi]
pub fn harness_bind_codex_app_server_thread(
    repo_root: String,
    task_id: String,
    thread_id: String,
) -> Result<String> {
    let session = harness::bind_codex_app_server_thread(
        std::path::Path::new(&repo_root),
        &task_id,
        &thread_id,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(session).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Record a bounded structured Codex app-server notification. The native core rejects unknown
/// event vocabularies and mismatched threads rather than accepting arbitrary JSON-RPC payloads.
#[napi]
pub fn harness_record_codex_app_server_event(
    repo_root: String,
    task_id: String,
    method: String,
    params_json: String,
) -> Result<String> {
    check_json_input(&params_json, "Codex app-server params JSON")?;
    let params = serde_json::from_str(&params_json).map_err(|error| {
        Error::from_reason(format!("invalid Codex app-server params JSON: {error}"))
    })?;
    let receipt = harness::record_codex_app_server_event(
        std::path::Path::new(&repo_root),
        &task_id,
        &method,
        &params,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Decide a Codex app-server approval request in Rust. Current decisions intentionally fail
/// closed until the protocol exposes canonical per-file write paths and a native command policy.
#[napi]
pub fn harness_decide_codex_app_server_approval(
    repo_root: String,
    task_id: String,
    method: String,
    params_json: String,
) -> Result<String> {
    check_json_input(&params_json, "Codex app-server params JSON")?;
    let params = serde_json::from_str(&params_json).map_err(|error| {
        Error::from_reason(format!("invalid Codex app-server params JSON: {error}"))
    })?;
    let decision = harness::decide_codex_app_server_approval(
        std::path::Path::new(&repo_root),
        &task_id,
        &method,
        &params,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(decision).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Execute one governed Codex app-server turn inside the Rust native addon. This is synchronous
/// by design: JavaScript only invokes the native bridge and then performs its usual post-run
/// reconciliation; it never parses app-server events or decides an approval.
#[napi]
pub fn harness_run_codex_app_server(
    repo_root: String,
    task_id: String,
    prompt: Option<String>,
) -> Result<String> {
    harness::run_codex_app_server_bridge(
        std::path::Path::new(&repo_root),
        &task_id,
        prompt.as_deref(),
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(serde_json::json!({"completed": true}))
}

/// Hand a prepared managed execution to ICARUS verification. This does not accept an agent
/// result or seal a task; it only records the durable execution-to-verification boundary.
#[napi]
pub fn harness_handoff_managed_task(repo_root: String, task_id: String) -> Result<String> {
    let receipt = harness::handoff_managed_task(std::path::Path::new(&repo_root), &task_id)
        .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// Record a typed adapter process boundary observed by the local managed launcher. This bridge
/// exposes no arbitrary event payload: only Rust's bounded lifecycle receipt can enter the audit
/// chain, so a presentation client cannot turn model prose into trusted execution evidence.
#[napi]
pub fn harness_record_adapter_lifecycle(
    repo_root: String,
    task_id: String,
    event_type: String,
    exit_code: Option<i32>,
) -> Result<String> {
    let receipt = harness::record_adapter_lifecycle(
        std::path::Path::new(&repo_root),
        &task_id,
        &event_type,
        exit_code,
    )
    .map_err(|error| Error::from_reason(error.to_string()))?;
    harness_json(
        serde_json::to_value(receipt).map_err(|error| Error::from_reason(error.to_string()))?,
    )
}

/// One recall hit returned to JS.
#[napi(object)]
pub struct MnemeHit {
    pub slot_id: u32,
    pub score: f64,
    pub text: String,
}

/// One stored record: slot id + its full-record text payload. Used by the Prisma adapter's loader
/// to hydrate every memory from `.amr` on open (Path B — `.amr` as the relational store).
#[napi(object)]
pub struct RecordRow {
    pub slot_id: u32,
    pub text: String,
}

/// One typed edge from a slot: target slot, edge type, weight. The relationship backend reads these
/// back to reconstruct relationship records from the `.amr` graph.
#[napi(object)]
pub struct EdgeRow {
    pub target: u32,
    pub edge_type: u8,
    pub weight: u8,
}

/// One page of a streaming record scan: the live records found plus the slot to resume from
/// (`next_slot` == u32::MAX when the scan is complete). Replaces all-at-once `all_records()`
/// for large shards — the caller never materializes the whole store in JS heap.
#[napi(object)]
pub struct RecordPage {
    pub rows: Vec<RecordRow>,
    pub next_slot: u32,
}

/// What the signature ledger says about one slot.
#[napi(object)]
pub struct SlotCheck {
    /// `verified`, `unsigned` or `failed`.
    pub status: String,
    pub key_id: Option<String>,
    pub alg: Option<String>,
    pub generation: Option<f64>,
    /// The slot holds a signed deletion.
    pub deleted: bool,
    /// A person accepted this record at migration: its signature proves it has not changed
    /// since then, not where it came from.
    pub adopted: bool,
    pub reason: Option<String>,
}

/// Records a person accepts at migration although 0.1.x left no valid signature for them.
#[napi(object)]
pub struct AdoptChoice {
    /// Every record that could not be proven.
    pub all: Option<bool>,
    /// Records whose 0.1.x signature holds for an earlier text of the record.
    pub superseded: Option<bool>,
    pub slots: Option<Vec<u32>>,
}

/// What a migration signed, or would sign.
#[napi(object)]
pub struct MigrationReport {
    /// Records whose 0.1.x signature verified.
    pub verified: u32,
    /// Deleted slots, given a signed deletion.
    pub deleted: u32,
    /// Slots signed by an earlier run.
    pub already: u32,
    /// Signed because the caller asked, marked as adopted.
    pub adopted: Vec<u32>,
    /// Without a 0.1.x signature: left unsigned and held back.
    pub unsigned: Vec<u32>,
    /// With a 0.1.x signature that does not verify: left unsigned and held back.
    pub invalid: Vec<u32>,
    /// Signed by 0.1.x with another text than they hold now: left unsigned and held back.
    pub superseded: Vec<u32>,
    pub unreadable: Vec<SlotFailure>,
    /// The encrypted copy of the store as it was, when this run encrypted it.
    pub backup: Option<String>,
    /// The git repository a plain store lies in: what was committed there stays readable.
    pub git_repository: Option<String>,
}

impl From<icarus_ledger::Migration> for MigrationReport {
    fn from(m: icarus_ledger::Migration) -> Self {
        Self {
            verified: m.verified,
            deleted: m.deleted,
            already: m.already,
            adopted: m.adopted,
            unsigned: m.unsigned,
            invalid: m.invalid,
            superseded: m.superseded,
            unreadable: m
                .unreadable
                .into_iter()
                .map(|(slot_id, reason)| SlotFailure { slot_id, reason })
                .collect(),
            backup: m.backup.map(|p| p.display().to_string()),
            git_repository: m.git_repository.map(|p| p.display().to_string()),
        }
    }
}

fn migration_input(
    old_keys: Option<Vec<Buffer>>,
    adopt: Option<AdoptChoice>,
) -> (Vec<Vec<u8>>, icarus_ledger::Adopt) {
    let keys = old_keys
        .unwrap_or_default()
        .into_iter()
        .map(|k| k.to_vec())
        .collect();
    let adopt = adopt.map_or_else(Default::default, |a| icarus_ledger::Adopt {
        all: a.all.unwrap_or(false),
        superseded: a.superseded.unwrap_or(false),
        slots: a.slots.unwrap_or_default().into_iter().collect(),
    });
    (keys, adopt)
}

#[napi(object)]
pub struct SlotFailure {
    pub slot_id: u32,
    pub reason: String,
}

/// Every slot of a store checked against its signature ledger.
#[napi(object)]
pub struct StoreCheck {
    pub ok: bool,
    pub verified: u32,
    pub deleted: u32,
    /// How many of the verified records were adopted at migration, not proven.
    pub adopted: u32,
    pub unsigned: Vec<u32>,
    pub failures: Vec<SlotFailure>,
    pub store_error: Option<String>,
    /// Written by 0.1.x: readable, not writable until migrated.
    pub legacy: bool,
    /// The store's files are encrypted.
    pub encrypted: bool,
    /// The audit log checked against the store; absent for a store without one.
    pub audit: Option<AuditCheck>,
    pub rollback: RollbackCheck,
}

/// The audit log of a store: its chain, its signatures and its checkpoints.
#[napi(object)]
pub struct AuditCheck {
    pub entries: f64,
    /// The last write that an SLH-DSA checkpoint covers; 0 when there is none.
    pub checkpointed: f64,
    pub failures: Vec<String>,
}

/// What the rollback anchor says.
#[napi(object)]
pub struct RollbackCheck {
    /// `matches`, `rolled_back`, `damaged` or `not_checked`.
    pub status: String,
    /// The last write the anchor saw, when the store matches it.
    pub write: Option<f64>,
    pub reason: Option<String>,
}

impl From<&AnchorStatus> for RollbackCheck {
    fn from(status: &AnchorStatus) -> Self {
        let (status, write, reason) = match status {
            AnchorStatus::Matches { epoch } => ("matches", Some(*epoch as f64), None),
            AnchorStatus::RolledBack(why) => ("rolled_back", None, Some(why.clone())),
            AnchorStatus::Damaged(why) => ("damaged", None, Some(why.clone())),
            AnchorStatus::NotChecked(why) => ("not_checked", None, Some(why.clone())),
        };
        RollbackCheck {
            status: status.into(),
            write,
            reason,
        }
    }
}

/// One write as the audit log records it.
#[napi(object)]
pub struct AuditRow {
    pub write: f64,
    /// Milliseconds since 1970, by the clock of the writer.
    pub time_ms: f64,
    pub op: String,
    pub source: String,
    pub key_id: String,
    pub alg: String,
    pub slots: Vec<u32>,
}

/// Forget the rollback anchor of a tenant, for a tenant that is deleted on purpose.
#[napi]
pub fn forget_anchor(data_root: String, org_id: String) -> Result<()> {
    let keys = KeyLocation::from_env().map_err(reason)?;
    icarus_ledger::forget_anchor(&PathBuf::from(data_root), &org_id, &keys.anchors).map_err(reason)
}

/// Where a write came from, for the audit log. Anything else is refused.
#[napi]
pub fn audit_sources() -> Vec<String> {
    icarus_ledger::audit::SOURCES
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn reason<E: std::fmt::Display>(e: E) -> Error {
    Error::from_reason(e.to_string())
}

/// Write the plain store an encrypted backup holds into the empty folder `into`, and return
/// its tenant. The vault must be the one the backup was made with.
#[napi]
pub fn restore_backup(
    backup: String,
    into: String,
    vault: Option<&vault::KeyVault>,
) -> Result<String> {
    let into = PathBuf::from(into);
    let mut signer: Box<dyn RecordSigner> = match vault {
        Some(vault) => Box::new(vault.shared()),
        None => Box::new(EnvSigner::new(
            KeyLocation::from_env().map_err(reason)?,
            &into,
        )),
    };
    icarus_ledger::restore_backup(signer.as_mut(), &PathBuf::from(backup), &into).map_err(reason)
}

/// Erase `tenant` with the opened vault: its data key and signing secrets are destroyed, the
/// signed erasure record goes to the erasure log beside the vault, and the store's folder is
/// removed. Refused while another process holds the store open. Returns JSON:
/// `{tenant, resumed, folderRemoved, log, epoch, store, head, at}`.
#[napi]
pub fn erase_store(
    data_root: String,
    tenant: String,
    dim: u32,
    vault: &vault::KeyVault,
) -> Result<String> {
    let keys = KeyLocation::from_env().map_err(reason)?;
    let mut signer = vault.shared();
    let done = icarus_ledger::erase_tenant(
        &PathBuf::from(data_root),
        &tenant,
        dim as usize,
        &keys,
        &mut signer,
    )
    .map_err(reason)?;
    Ok(serde_json::json!({
        "tenant": done.record.tenant,
        "resumed": done.resumed,
        "folderRemoved": done.folder_removed,
        "log": done.log.display().to_string(),
        "epoch": done.record.epoch,
        "store": icarus_ledger::anchor_hex(&done.record.store),
        "head": icarus_ledger::anchor_hex(&done.record.head),
        "at": done.record.at,
    })
    .to_string())
}

/// Export the store of `tenant` to the new file `out`: verified first, refused when it does not
/// verify. Sealed under the tenant's key unless `plaintext` is set. Returns JSON:
/// `{path, plaintext, verified, bytes}`.
#[napi]
pub fn export_store(
    data_root: String,
    tenant: String,
    dim: u32,
    out: String,
    plaintext: bool,
    vault: &vault::KeyVault,
) -> Result<String> {
    let keys = KeyLocation::from_env().map_err(reason)?;
    let mut signer = vault.shared();
    let done = icarus_ledger::export_tenant(
        &PathBuf::from(data_root),
        &tenant,
        dim as usize,
        &keys,
        &mut signer,
        &PathBuf::from(out),
        plaintext,
    )
    .map_err(reason)?;
    Ok(serde_json::json!({
        "path": done.path.display().to_string(),
        "plaintext": done.plaintext,
        "verified": done.verified,
        "bytes": done.bytes,
    })
    .to_string())
}

/// The erasure log beside the vault, each line verified against the tenant's public key.
/// Returns a JSON array of `{tenant, at, epoch, store, head, keyId, verified}`.
#[napi]
pub fn erasure_log() -> Result<String> {
    let keys = KeyLocation::from_env().map_err(reason)?;
    let entries = icarus_ledger::erasure_log(&keys).map_err(reason)?;
    Ok(serde_json::Value::Array(
        entries
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "tenant": e.tenant,
                    "at": e.at,
                    "epoch": e.epoch,
                    "store": e.store,
                    "head": e.head,
                    "keyId": e.key_id,
                    "verified": e.verified,
                })
            })
            .collect(),
    )
    .to_string())
}

/// A per-org mneme store (wraps one `.amr` shard). Every write is signed before it is
/// committed; there is no way to write through this class without the tenant's signing key.
///
/// Holds a native id→slot index (u64 hash of the record's JSON `id` → candidate slots) so JS
/// never needs an in-heap Map of every record — the index costs ~24 bytes/record in Rust
/// (no GC pressure) vs ~1-2KB/record for parsed JS objects, which was the scale wall.
#[napi]
pub struct MnemeStore {
    shard: SignedShard,
    signer: Box<dyn RecordSigner>,
    dim: usize,
    id_index: HashMap<u64, Vec<u32>>,
}

#[napi]
impl MnemeStore {
    /// Open (or create) the shard for `org_id` under `data_root` with embedding dimension `dim`.
    /// Builds the id→slot index with one mmap scan of live slots.
    ///
    /// The store is encrypted, so opening it needs the vault: pass the opened one, or one is
    /// opened from the environment (ICARUS_PASSPHRASE, key file or OS key store).
    #[napi(factory)]
    pub fn open(
        data_root: String,
        org_id: String,
        dim: u32,
        vault: Option<&vault::KeyVault>,
    ) -> Result<Self> {
        let data_root = PathBuf::from(data_root);
        let keys = KeyLocation::from_env().map_err(reason)?;
        let mut signer: Box<dyn RecordSigner> = match vault {
            Some(vault) => Box::new(vault.shared()),
            None => Box::new(EnvSigner::new(keys.clone(), &data_root)),
        };
        let mut shard = SignedShard::open(&data_root, &org_id, dim as usize, keys, signer.as_mut())
            .map_err(reason)?;
        shard.set_source("node").map_err(reason)?;
        let mut store = MnemeStore {
            shard,
            signer,
            dim: dim as usize,
            id_index: HashMap::new(),
        };
        store.rebuild_id_index()?;
        Ok(store)
    }

    fn rebuild_id_index(&mut self) -> Result<()> {
        self.id_index.clear();
        let n = self.shard.slot_count();
        for idx in 0..n {
            if let Ok(hit) = self.shard.get(idx) {
                if let Some(id) = extract_id(&hit.text) {
                    let h = hash_id(id);
                    self.id_index.entry(h).or_default().push(idx);
                }
            }
        }
        Ok(())
    }

    fn index_add(&mut self, text: &str, slot: u32) {
        if let Some(id) = extract_id(text) {
            let h = hash_id(id);
            let v = self.id_index.entry(h).or_default();
            if !v.contains(&slot) {
                v.push(slot);
            }
        }
    }

    /// The index key of the record in `slot`, read before a write that may move it.
    fn index_key(&mut self, slot: u32) -> Option<u64> {
        let hit = self.shard.get(slot).ok()?;
        extract_id(&hit.text).map(hash_id)
    }

    /// Forget `slot` under `key`. Only after the write succeeded: a refused write must leave the
    /// record findable.
    fn index_remove(&mut self, key: Option<u64>, slot: u32) {
        let Some(h) = key else { return };
        if let Some(v) = self.id_index.get_mut(&h) {
            v.retain(|s| *s != slot);
            if v.is_empty() {
                self.id_index.remove(&h);
            }
        }
    }

    /// Sign with an already opened vault (the CLI asks for a passphrase, the engine never does).
    #[napi]
    pub fn attach_vault(&mut self, vault: &vault::KeyVault) {
        self.signer = Box::new(vault.shared());
    }

    /// Check one slot: its content, its signed place and the signature.
    #[napi]
    pub fn verify_slot(&mut self, slot_id: u32) -> Result<SlotCheck> {
        let mut out = SlotCheck {
            status: String::new(),
            key_id: None,
            alg: None,
            generation: None,
            deleted: false,
            adopted: false,
            reason: None,
        };
        match self.shard.verify_slot(slot_id).map_err(reason)? {
            SlotStatus::Verified {
                key_id,
                alg,
                generation,
                deleted,
                adopted,
            } => {
                out.status = "verified".into();
                out.key_id = Some(key_id);
                out.alg = Some(alg.name().into());
                out.generation = Some(generation as f64);
                out.deleted = deleted;
                out.adopted = adopted;
            }
            SlotStatus::Unsigned => out.status = "unsigned".into(),
            SlotStatus::Failed(why) => {
                out.status = "failed".into();
                out.reason = Some(why);
            }
        }
        Ok(out)
    }

    /// True for a store written by 0.1.x: no signed ledger yet, so it opens for reading only.
    #[napi]
    pub fn is_legacy(&self) -> bool {
        self.shard.is_legacy()
    }

    /// True for a store that is not encrypted: it opens for reading only until `migrate()`.
    #[napi]
    pub fn needs_migration(&self) -> bool {
        self.shard.needs_migration()
    }

    /// True when the store's files are encrypted.
    #[napi]
    pub fn is_encrypted(&self) -> bool {
        self.shard.is_sealed()
    }

    /// What `migrate()` would do. Nothing is written. `old_keys` are 0.1.x public keys
    /// (the file `ml-dsa-pk`) beside the one the key vault holds.
    #[napi]
    pub fn plan_migration(
        &mut self,
        old_keys: Option<Vec<Buffer>>,
        adopt: Option<AdoptChoice>,
    ) -> Result<MigrationReport> {
        let (keys, adopt) = migration_input(old_keys, adopt);
        Ok(self
            .shard
            .plan_migration(&keys, &adopt)
            .map_err(reason)?
            .into())
    }

    /// Encrypt a plain store and sign what it holds, keeping an encrypted backup of it as it
    /// was. It can be stopped anywhere and run again. Run it again to adopt records left out.
    #[napi]
    pub fn migrate(
        &mut self,
        old_keys: Option<Vec<Buffer>>,
        adopt: Option<AdoptChoice>,
    ) -> Result<MigrationReport> {
        let (keys, adopt) = migration_input(old_keys, adopt);
        let report = self
            .shard
            .migrate(self.signer.as_mut(), &keys, &adopt)
            .map_err(reason)?;
        // What was held back a moment ago can be found by id now.
        self.rebuild_id_index()?;
        Ok(report.into())
    }

    /// The text of a record whether it is signed or not, to show a person who decides about
    /// adopting it. Every other read holds unsigned records back.
    #[napi]
    pub fn inspect_slot(&mut self, slot_id: u32) -> Result<String> {
        self.shard
            .inspect(slot_id)
            .map(|h| h.text)
            .map_err(|e| Error::from_reason(e.to_string()))
    }

    /// Name the program that writes, for the audit log: one of `audit_sources()`.
    #[napi]
    pub fn set_audit_source(&mut self, source: String) -> Result<()> {
        self.shard.set_source(&source).map_err(reason)
    }

    /// The writes from number `from_write` on, at most `limit`, as the audit log records them.
    /// `verify_all()` checks their signatures.
    #[napi]
    pub fn audit_entries(&mut self, from_write: f64, limit: u32) -> Result<Vec<AuditRow>> {
        let entries = self
            .shard
            .audit_entries(from_write as u64, limit as usize)
            .map_err(reason)?;
        Ok(entries
            .into_iter()
            .map(|e| AuditRow {
                write: e.seq as f64,
                time_ms: (e.at / 1_000_000) as f64,
                op: e.op.name().into(),
                source: e.source,
                key_id: e.key_id,
                alg: e.alg.name().into(),
                slots: e.changes.iter().map(|t| t.slot).collect(),
            })
            .collect())
    }

    /// The number of the last write.
    #[napi]
    pub fn audit_position(&self) -> f64 {
        self.shard.position().0 as f64
    }

    /// Sign the head of the audit log with the SLH-DSA checkpoint key. Returns the number of
    /// the last write now covered. Done by itself every 1024 writes.
    #[napi]
    pub fn audit_checkpoint(&mut self) -> Result<f64> {
        let covered = self
            .shard
            .audit_checkpoint(self.signer.as_mut())
            .map_err(reason)?;
        Ok(covered as f64)
    }

    /// The rollback anchor of the store as it is now, as JSON, to keep somewhere else.
    #[napi]
    pub fn anchor_export(&mut self) -> Result<String> {
        Ok(self.shard.anchor_export().map_err(reason)?.to_json())
    }

    /// Compare the store with an anchor exported earlier.
    #[napi]
    pub fn anchor_check(&mut self, anchor: String) -> Result<RollbackCheck> {
        let anchor = Anchor::parse(anchor.as_bytes()).map_err(reason)?;
        let status = self.shard.check_anchor(&anchor).map_err(reason)?;
        Ok(RollbackCheck::from(&status))
    }

    /// Accept the store as it is although the anchor had seen a later or different state, for
    /// example after restoring a backup on purpose. The audit log records the decision.
    #[napi]
    pub fn anchor_accept(&mut self) -> Result<()> {
        self.shard
            .anchor_accept(self.signer.as_mut())
            .map_err(reason)
    }

    /// Why what this store returns is not to be taken as it is, or null. Reading every record
    /// again is `verify_all`.
    #[napi]
    pub fn integrity_warning(&mut self) -> Option<String> {
        self.shard.integrity_warning()
    }

    /// Check every slot of the store against the signature ledger, the audit log and the
    /// rollback anchor. A missing anchor does not make `ok` false: look at `rollback`.
    #[napi]
    pub fn verify_all(&mut self) -> Result<StoreCheck> {
        let report = self.shard.verify_all().map_err(reason)?;
        Ok(StoreCheck {
            ok: report.ok(),
            verified: report.verified,
            deleted: report.deleted,
            adopted: report.adopted,
            unsigned: report.unsigned,
            failures: report
                .failures
                .into_iter()
                .map(|(slot_id, reason)| SlotFailure { slot_id, reason })
                .collect(),
            store_error: report.store_error,
            legacy: report.legacy,
            encrypted: report.encrypted,
            audit: report.audit.map(|a| AuditCheck {
                entries: a.entries as f64,
                checkpointed: a.checkpointed as f64,
                failures: a.failures,
            }),
            rollback: RollbackCheck::from(&report.rollback),
        })
    }

    /// Insert a memory (text + embedding). `valid_from` is nanoseconds (0 = unspecified).
    /// Returns the stable slot id.
    #[napi]
    pub fn insert(&mut self, text: String, vector: Float32Array, valid_from: i64) -> Result<u32> {
        let v: Vec<f32> = vector.to_vec();
        if v.len() != self.dim {
            return Err(Error::from_reason(format!(
                "vector dim {} != store dim {}",
                v.len(),
                self.dim
            )));
        }
        let mut m = MemoryInput::new(text.clone(), v);
        m.valid_from = valid_from;
        let slot = self.shard.insert(self.signer.as_mut(), m).map_err(reason)?;
        self.index_add(&text, slot);
        Ok(slot)
    }

    /// Insert tagged with a layer (0=memory, 1=evidence, 2=cognitive). Lets one shard hold all 3
    /// HIVEMIND layers, separated, for layer-filtered recall.
    #[napi]
    pub fn insert_layered(
        &mut self,
        text: String,
        vector: Float32Array,
        valid_from: i64,
        layer: u8,
    ) -> Result<u32> {
        let v: Vec<f32> = vector.to_vec();
        if v.len() != self.dim {
            return Err(Error::from_reason(format!(
                "vector dim {} != store dim {}",
                v.len(),
                self.dim
            )));
        }
        let mut m = MemoryInput::new(text.clone(), v);
        m.valid_from = valid_from;
        m.layer = layer;
        let slot = self.shard.insert(self.signer.as_mut(), m).map_err(reason)?;
        self.index_add(&text, slot);
        Ok(slot)
    }

    /// Start the HNSW overlay over all current vectors (F11). The graph is built in a background
    /// thread: this returns once the vectors are copied, and recall is an exact scan until the
    /// graph is complete, with the same answers. Closing the store stops a build that is running.
    #[napi]
    pub fn enable_hnsw(&mut self) -> Result<()> {
        self.shard
            .enable_hnsw()
            .map_err(|e| Error::from_reason(e.to_string()))
    }

    /// Train this shard's PQ (Product Quantization) codebook and encode every live vector into
    /// its compact `vector_pq` code, enabling `recall_pq()`. Deterministic given `seed` (same
    /// seed -> same codebook -> same recall_pq results, useful for reproducible tests). This is
    /// the ONLY way to make `pq_trained()` true / `recall_pq()` usable — there is no implicit
    /// auto-train, so a caller always knows exactly when the (real, one-time) training cost was
    /// paid. Blocks the event loop for its duration (k-means over every live vector) — like
    /// `enable_hnsw()`/`compact()`, call it after a bulk load or from a background job, not on a
    /// per-request path. Safe to call again later (e.g. after significant growth) to retrain.
    #[napi]
    pub fn train_pq(&mut self, seed: f64) -> Result<()> {
        self.shard.train_pq(seed as u64).map_err(reason)
    }

    /// True if `train_pq()` has run at least once for this shard.
    #[napi]
    pub fn pq_trained(&mut self) -> bool {
        self.shard.pq_trained()
    }

    /// PQ/ADC-backed recall — an alternative to `recall()`'s HNSW/brute path with a different
    /// tradeoff: fast to build always, fast to QUERY only at small/medium shard sizes (measured
    /// on real bge-m3 data: at 10k vectors it beats HNSW on both build time and query latency at
    /// equal recall; at 100k it still builds ~6x faster but queries ~3x slower than HNSW at
    /// equal recall — PQ stays O(n) per query with a cheap per-item cost, HNSW's near-O(log n)
    /// traversal wins as the shard grows). Good fit: shards you rebuild often (dev/test, small
    /// orgs, frequently-retrained data) where build time matters more than the last few ms of
    /// query latency. NOT a drop-in replacement for `recall()` at real scale — measure your own
    /// shard size before choosing this over HNSW.
    ///
    /// FAILS CLOSED, not silently wrong: throws a clear error if `train_pq()` hasn't run yet,
    /// rather than falling back to some other path a caller didn't ask for — a correctness
    /// primitive should never guess which search the caller wanted.
    #[napi]
    pub fn recall_pq(&mut self, query: Float32Array, top_k: u32) -> Result<Vec<MnemeHit>> {
        if !self.shard.pq_trained() {
            return Err(Error::from_reason(
                "recall_pq: no PQ codebook trained yet — call train_pq() first (see pq_trained())"
                    .to_string(),
            ));
        }
        let q: Vec<f32> = query.to_vec();
        let hits = self
            .shard
            .recall_pq(&q, &Filter::default(), top_k as usize)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Recall the top-`top_k` memories for `query`.
    #[napi]
    pub fn recall(&mut self, query: Float32Array, top_k: u32) -> Result<Vec<MnemeHit>> {
        let q: Vec<f32> = query.to_vec();
        let hits = self
            .shard
            .recall(&q, &Filter::default(), top_k as usize)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Layer-filtered recall: `layer` 0=memory, 1=evidence, 2=cognitive; pass -1 for all layers.
    /// This is how the 3 layers are queried separately from one shard (recall=memory,
    /// provenance=evidence, synthesis=cognitive), exactly like a Qdrant `layer` filter.
    #[napi]
    pub fn recall_layer(
        &mut self,
        query: Float32Array,
        top_k: u32,
        layer: i32,
    ) -> Result<Vec<MnemeHit>> {
        let q: Vec<f32> = query.to_vec();
        let filter = Filter {
            layer: if layer < 0 { None } else { Some(layer as u8) },
            ..Default::default()
        };
        let hits = self
            .shard
            .recall(&q, &filter, top_k as usize)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Add a typed edge `slot_id` --(edge_type)--> `target` (unbounded; overflows to `.edg`).
    /// edge_type: 1=Mentions 2=Updates 3=Derives 4=Contradicts 5=PartOf 6=Extends.
    #[napi]
    pub fn add_edge(&mut self, slot_id: u32, target: u32, edge_type: u8, weight: u8) -> Result<()> {
        self.shard
            .add_edge(self.signer.as_mut(), slot_id, target, edge_type, weight)
            .map_err(reason)
    }

    /// Typed graph traversal from `seed`, following ONLY `edge_type`, up to `max_hops`. Returns
    /// reachable slot ids (HIVEMIND `traverse_graph` parity, served from the one shard).
    #[napi]
    pub fn traverse_typed(&mut self, seed: u32, edge_type: u8, max_hops: u8) -> Result<Vec<u32>> {
        self.shard
            .traverse_typed(&[seed], edge_type, max_hops)
            .map_err(|e| Error::from_reason(e.to_string()))
    }

    /// Bi-temporal point-in-time: the version of a memory current as of transaction time
    /// `txn_time` (ns), walking the Updates chain from `head_slot`. Returns the slot id, or -1 if
    /// not yet known (HIVEMIND `hivemind_at` / `timeline` parity).
    #[napi]
    pub fn as_of(&mut self, head_slot: u32, txn_time: i64) -> Result<i64> {
        let r = self
            .shard
            .as_of(head_slot, txn_time)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(r.map(|s| s as i64).unwrap_or(-1))
    }

    /// Insert with explicit bi-temporal stamps: `created_at` (transaction time — when learned)
    /// and `valid_from` (valid time — when true), both ns. `created_at` drives `as_of`.
    #[napi]
    pub fn insert_at(
        &mut self,
        text: String,
        vector: Float32Array,
        created_at: i64,
        valid_from: i64,
    ) -> Result<u32> {
        let mut m = MemoryInput::new(text.clone(), vector.to_vec());
        m.created_at = Some(created_at);
        m.valid_from = valid_from;
        let slot = self.shard.insert(self.signer.as_mut(), m).map_err(reason)?;
        self.index_add(&text, slot);
        Ok(slot)
    }

    /// Update memory `old_slot` with a new version: inserts, auto-links new--Updates-->old, marks
    /// old superseded. Recall then returns only the latest; `as_of` reaches the history. `created_at`
    /// is the transaction time of the new version (drives `as_of`). Returns the new slot id.
    #[napi]
    pub fn update(
        &mut self,
        old_slot: u32,
        text: String,
        vector: Float32Array,
        created_at: i64,
        valid_from: i64,
    ) -> Result<u32> {
        let mut m = MemoryInput::new(text.clone(), vector.to_vec());
        m.created_at = Some(created_at);
        m.valid_from = valid_from;
        // The same record id moves to the new slot.
        let key = self.index_key(old_slot);
        let slot = self
            .shard
            .update(self.signer.as_mut(), old_slot, m)
            .map_err(reason)?;
        self.index_remove(key, old_slot);
        self.index_add(&text, slot);
        Ok(slot)
    }

    /// Delete (tombstone) a memory by slot id.
    #[napi]
    pub fn delete(&mut self, slot_id: u32) -> Result<()> {
        let key = self.index_key(slot_id);
        self.shard
            .delete(self.signer.as_mut(), slot_id)
            .map_err(reason)?;
        self.index_remove(key, slot_id);
        Ok(())
    }

    /// Rewrite a live slot's record TEXT in place (vector/layer/temporal/edges untouched) —
    /// the durability primitive for metadata-only mutations (tags, recall reinforcement,
    /// is_latest supersession flips). Old text bytes are reclaimed by `compact()`.
    #[napi]
    pub fn rewrite_text(&mut self, slot_id: u32, text: String) -> Result<()> {
        // The id may (rarely) change with the rewrite — remap defensively.
        let key = self.index_key(slot_id);
        self.shard
            .rewrite_text(self.signer.as_mut(), slot_id, &text)
            .map_err(reason)?;
        self.index_remove(key, slot_id);
        self.index_add(&text, slot_id);
        Ok(())
    }

    /// Resolve a record's JSON `id` to its live slot, or -1. Served from the native id index
    /// (hash → candidate slots, exact-verified against slot text) — O(1), no JS-side Map needed.
    #[napi]
    pub fn find_by_id(&mut self, id: String) -> Result<i64> {
        let h = hash_id(&id);
        let candidates = match self.id_index.get(&h) {
            Some(v) => v.clone(),
            None => return Ok(-1),
        };
        // Corrections append a new slot with the same JSON id. Rebuilding the index visits
        // old slots first; metadata rewrites can also reorder the candidate vector. Resolve
        // the greatest live matching slot, independent of candidate insertion order.
        let mut latest = None;
        for slot in candidates {
            if let Ok(hit) = self.shard.get(slot) {
                if extract_id(&hit.text) == Some(id.as_str()) {
                    latest = Some(latest.map_or(slot, |previous: u32| previous.max(slot)));
                }
            }
        }
        Ok(latest.map_or(-1, |slot| slot as i64))
    }

    /// Read one live slot's record text. `Err` for tombstoned/never-used slots.
    #[napi]
    pub fn slot_text(&mut self, slot_id: u32) -> Result<String> {
        self.shard
            .get(slot_id)
            .map(|h| h.text)
            .map_err(|e| Error::from_reason(e.to_string()))
    }

    /// Streaming record scan: up to `limit` live records starting at slot `from_slot`, plus the
    /// slot to resume from (u32::MAX when done). O(page) JS heap instead of O(shard).
    #[napi]
    pub fn records_page(&mut self, from_slot: u32, limit: u32) -> Result<RecordPage> {
        let n = self.shard.slot_count();
        let mut rows = Vec::with_capacity(limit as usize);
        let mut idx = from_slot;
        while idx < n && rows.len() < limit as usize {
            if let Ok(hit) = self.shard.get(idx) {
                rows.push(RecordRow {
                    slot_id: idx,
                    text: hit.text,
                });
            }
            idx += 1;
        }
        let next_slot = if idx >= n { u32::MAX } else { idx };
        Ok(RecordPage { rows, next_slot })
    }

    /// Native BM25 lexical search over every live record's stored text. Full corpus-wide
    /// document-frequency/IDF statistics (see `bm25.rs`), not a substring or prefix heuristic --
    /// this is the engine's first lexical search of any kind. `MnemeStore` previously had vector
    /// recall, graph edges, and temporal operations, and nothing that scored on TEXT at all.
    ///
    /// KNOWN LIMITATION, STATED RATHER THAN HIDDEN: `Hit` does not currently surface a record's
    /// layer, so this scans every live slot regardless of the 0/1/2 layer used by
    /// `insert_layered`/`recall_layer`. A caller needing "evidence only" or "memory only" lexical
    /// search must filter the returned ids against a layer lookup of its own for now; adding a
    /// layer to `Hit` (or a native filtered variant) is the natural follow-up, not done here.
    ///
    /// O(shard) per call: two passes over every live record (corpus stats, then scoring), same
    /// cost shape as the JS-side scan-based lexical lanes this engine's callers already use in
    /// production. A persistent postings index for O(matching-docs) query cost at very large
    /// corpora is a further step, not this one.
    #[napi]
    pub fn bm25_search(&mut self, query: String, top_k: u32) -> Result<Vec<MnemeHit>> {
        let n = self.shard.slot_count();
        let mut rows: Vec<(u32, String)> = Vec::new();
        for idx in 0..n {
            if let Ok(hit) = self.shard.get(idx) {
                rows.push((idx, hit.text));
            }
        }
        let docs: Vec<Bm25Doc> = rows
            .iter()
            .map(|(id, text)| Bm25Doc { id: *id, text })
            .collect();
        let hits = bm25_search(&docs, &query, top_k as usize, Bm25Params::default());
        // Re-attach each hit's text for a result shape consistent with recall()/recall_layer().
        let text_by_id: HashMap<u32, &String> = rows.iter().map(|(id, text)| (*id, text)).collect();
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.id,
                score: h.score,
                text: text_by_id
                    .get(&h.id)
                    .map(|t| (*t).clone())
                    .unwrap_or_default(),
            })
            .collect())
    }

    /// Number of live memories in the shard.
    #[napi]
    pub fn live_count(&mut self) -> u32 {
        self.shard.live_count()
    }

    /// Read a slot's typed edges (target, type, weight) — for reconstructing relationship records.
    #[napi]
    pub fn slot_edges(&mut self, slot: u32) -> Result<Vec<EdgeRow>> {
        let edges = self
            .shard
            .slot_edges(slot)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(edges
            .into_iter()
            .map(|(target, edge_type, weight)| EdgeRow {
                target,
                edge_type,
                weight,
            })
            .collect())
    }

    /// Scan every live slot and return its (slot_id, full-record text). The Prisma adapter calls
    /// this once on open to hydrate all records from `.amr` — making `.amr` the relational store.
    #[napi]
    pub fn all_records(&mut self) -> Result<Vec<RecordRow>> {
        let n = self.shard.slot_count();
        let mut out = Vec::with_capacity(n as usize);
        for idx in 0..n {
            // get() returns Err for tombstoned/empty slots — skip those, keep the live ones.
            if let Ok(hit) = self.shard.get(idx) {
                out.push(RecordRow {
                    slot_id: idx,
                    text: hit.text,
                });
            }
        }
        Ok(out)
    }

    /// Compact the text region, reclaiming bytes of deleted memories. Returns bytes reclaimed.
    /// A maintenance op — run when the shard is idle.
    #[napi]
    pub fn compact(&mut self) -> Result<f64> {
        self.shard.compact().map(|n| n as f64).map_err(reason)
    }

    /// Flush to disk.
    #[napi]
    pub fn flush(&mut self) -> Result<()> {
        self.shard.flush().map_err(reason)
    }
}
